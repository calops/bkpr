//! Palette-independent section geometry for floating search pickers.

use crate::{Rect, Role, RoleSpan, window};
use bkpr_protocol::{ColorSource, Frame, Size};

/// Shared search, results and optional details card geometry, in overlay cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerLayout {
    /// Search heading row.
    pub title: Rect,
    /// Search editor row.
    pub input: Rect,
    /// Painted and interactive result rows.
    pub results: Rect,
    /// Details content, empty for a two-card picker.
    pub details: Rect,
    cards: [(Rect, Rect); 3],
    count: usize,
}

impl PickerLayout {
    /// Build floating cards, or return `None` when compact content is necessary.
    pub fn new(size: Size, details: bool) -> Option<Self> {
        Self::build(size, details, false)
    }

    /// Build full-width search, results and details cards at every supported width.
    ///
    /// Results retain at least three rows and details retain at least three rows.
    /// Returns `None` below eight columns or fourteen rows; callers may then use
    /// compact content. Borders and content bounds are independent of graphics.
    pub fn stacked(size: Size) -> Option<Self> {
        Self::build(size, true, true)
    }

    fn build(size: Size, details: bool, stacked: bool) -> Option<Self> {
        if size.cols < if stacked { 8 } else { 40 } || size.rows < if details { 14 } else { 8 } {
            return None;
        }
        let search = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: 4,
        };
        let body = Rect {
            y: 4,
            height: size.rows - 4,
            ..search
        };
        let (results, detail) = if !details {
            (body, Rect::default())
        } else if !stacked && size.cols >= 84 {
            let split = (u32::from(size.cols) * 2 / 5) as u16;
            (
                Rect {
                    width: split,
                    ..body
                },
                Rect {
                    x: split,
                    width: size.cols - split,
                    ..body
                },
            )
        } else {
            let split = ((u32::from(body.height) * 2 / 5) as u16).max(if stacked { 5 } else { 4 });
            (
                Rect {
                    height: split,
                    ..body
                },
                Rect {
                    y: 4 + split,
                    height: body.height - split,
                    ..body
                },
            )
        };
        let inset = |rect: Rect| Rect {
            x: rect.x + 2,
            y: rect.y + 1,
            width: rect.width - 4,
            height: rect.height - 2,
        };
        let title = Rect {
            x: 2,
            y: 1,
            width: size.cols - 4,
            height: 1,
        };
        let result_content = inset(results);
        let detail_content = if details {
            inset(detail)
        } else {
            Rect::default()
        };
        Some(Self {
            title,
            input: Rect { y: 2, ..title },
            results: result_content,
            details: detail_content,
            cards: [
                (search, Rect { height: 2, ..title }),
                (results, result_content),
                (detail, detail_content),
            ],
            count: if details { 3 } else { 2 },
        })
    }

    /// Outer and content rectangles in Search, Results, Details order.
    pub fn cards(&self) -> &[(Rect, Rect)] {
        &self.cards[..self.count]
    }

    fn rim_rows(&self, rims: [window::PopupRim; 3]) -> Vec<window::TextLine> {
        self.cards()
            .iter()
            .zip(rims)
            .flat_map(|((outer, _), rim)| {
                rim.rows(
                    Size {
                        cols: outer.width,
                        rows: outer.height,
                        cell_width: 0,
                        cell_height: 0,
                    },
                    "",
                )
                .into_iter()
                .map(|(mut rect, text, selected)| {
                    rect.x += outer.x;
                    rect.y += outer.y;
                    (rect, text, selected)
                })
            })
            .collect()
    }

    fn rim_spans(&self, rims: [window::PopupRim; 3]) -> Vec<RoleSpan> {
        self.cards()
            .iter()
            .zip(rims)
            .filter(|&(_, rim)| rim == window::PopupRim::Outline)
            .flat_map(|((outer, _), _)| {
                window::theme_spans(Size {
                    cols: outer.width,
                    rows: outer.height,
                    cell_width: 0,
                    cell_height: 0,
                })
                .into_iter()
                .skip(1)
                .map(|mut span| {
                    span.rect.x += outer.x;
                    span.rect.y += outer.y;
                    span
                })
            })
            .collect()
    }

    /// Paint plain card rims and a single separator where adjoining fill-only
    /// cards can't be distinguished by color. Content and hit bounds don't move.
    pub fn decoration(
        &self,
        rims: [window::PopupRim; 3],
        fills: [ColorSource; 3],
    ) -> (Vec<window::TextLine>, Vec<RoleSpan>) {
        let mut rows = self.rim_rows(rims);
        let mut spans = self.rim_spans(rims);
        let needs_rule = |a: usize, b: usize| {
            rims[a] == window::PopupRim::Fill
                && rims[b] == window::PopupRim::Fill
                && window::PopupRim::between(fills[a], fills[b]) == window::PopupRim::Outline
        };
        let results = self.cards[1].0;
        let details = self.cards[2].0;
        let side_by_side = self.count == 3 && results.y == details.y;
        let above_results = needs_rule(0, 1);
        let above_details = if side_by_side {
            needs_rule(0, 2)
        } else {
            self.count == 3 && needs_rule(1, 2)
        };
        for (area, draw) in [(results, above_results), (details, above_details)] {
            if draw {
                let rule = Rect { height: 1, ..area };
                rows.push((rule, "─".repeat(usize::from(rule.width)), false));
                spans.push(RoleSpan {
                    rect: rule,
                    role: Role::Border,
                });
            }
        }
        if side_by_side && needs_rule(1, 2) {
            let rule = Rect {
                width: 1,
                ..details
            };
            spans.push(RoleSpan {
                rect: rule,
                role: Role::Border,
            });
            let junction = match (above_results, above_details) {
                (true, true) => "┬",
                (true, false) => "╮",
                (false, true) => "╭",
                (false, false) => "│",
            };
            rows.extend((rule.y..rule.y + rule.height).map(|y| {
                let glyph = if y == rule.y { junction } else { "│" };
                (
                    Rect {
                        y,
                        height: 1,
                        ..rule
                    },
                    glyph.into(),
                    false,
                )
            }));
        }
        (rows, spans)
    }

    /// Paint rounded borders without disturbing content, resources or the caret.
    pub fn decorate(&self, frame: &mut Frame) {
        for (rect, label, selected) in self.rim_rows([window::PopupRim::Outline; 3]) {
            crate::text(frame, rect.x, rect.y, &label, selected);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_cards_keep_full_width_and_useful_heights_across_width_boundary() {
        for cols in [8, 39, 40, 83, 84, 120] {
            for rows in [14, 15, 36, u16::MAX] {
                let size = Size {
                    cols,
                    rows,
                    cell_width: 9,
                    cell_height: 18,
                };
                let layout = PickerLayout::stacked(size).unwrap();
                assert_eq!(layout.cards().len(), 3);
                assert!(layout.results.height >= 3);
                assert!(layout.details.height >= 3);
                assert_eq!(layout.results.width, cols - 4);
                assert_eq!(layout.details.width, cols - 4);
                assert!(layout.results.y + layout.results.height < layout.details.y);
                for (outer, content) in layout.cards() {
                    assert_eq!(outer.x, 0);
                    assert_eq!(outer.width, cols);
                    assert!(u32::from(outer.y) + u32::from(outer.height) <= u32::from(rows));
                    assert!(content.y > outer.y);
                    assert!(content.y + content.height < outer.y + outer.height);
                }
            }
        }
        for (cols, rows) in [(7, 14), (8, 13), (0, 0)] {
            assert!(
                PickerLayout::stacked(Size {
                    cols,
                    rows,
                    cell_width: 9,
                    cell_height: 18,
                })
                .is_none()
            );
        }
    }

    #[test]
    fn sections_and_borders_share_bounded_geometry_at_responsive_boundaries() {
        for cols in [40, 83, 84, 120] {
            for details in [false, true] {
                let size = Size {
                    cols,
                    rows: 14,
                    cell_width: 9,
                    cell_height: 18,
                };
                let layout = PickerLayout::new(size, details).unwrap();
                assert_eq!(layout.cards().len(), if details { 3 } else { 2 });
                for (outer, content) in layout.cards() {
                    assert!(content.x > outer.x && content.y > outer.y);
                    assert!(content.x + content.width < outer.x + outer.width);
                    assert!(content.y + content.height < outer.y + outer.height);
                    let rows = layout.rim_rows([window::PopupRim::Outline; 3]);
                    assert!(rows.iter().any(|(rect, text, _)| rect.x == outer.x
                        && rect.y == outer.y
                        && text.starts_with('╭')
                        && text.ends_with('╮')));
                    assert!(
                        rows.iter()
                            .all(|(rect, _, _)| rect.x + rect.width <= cols && rect.y < size.rows)
                    );
                }
                if details {
                    assert_eq!(layout.results.y == layout.details.y, cols >= 84);
                }
            }
        }
        assert!(
            PickerLayout::new(
                Size {
                    cols: 39,
                    rows: 30,
                    cell_width: 9,
                    cell_height: 18,
                },
                true
            )
            .is_none()
        );
        assert!(
            PickerLayout::new(
                Size {
                    cols: 80,
                    rows: 13,
                    cell_width: 9,
                    cell_height: 18,
                },
                true
            )
            .is_none()
        );
    }

    #[test]
    fn matching_cards_share_one_rule_without_framing_the_search_input() {
        let body = ColorSource::Rgb([60; 3]);
        let fills = [ColorSource::Rgb([120; 3]), body, body];
        for cols in [64, 96] {
            let size = Size {
                cols,
                rows: 22,
                cell_width: 8,
                cell_height: 16,
            };
            let layout = PickerLayout::new(size, true).unwrap();
            let details = layout.cards()[2].0;
            let (rows, roles) = layout.decoration([window::PopupRim::Fill; 3], fills);
            let vertical = details.x != 0;
            let rule = if vertical {
                Rect {
                    width: 1,
                    ..details
                }
            } else {
                Rect {
                    height: 1,
                    ..details
                }
            };
            assert_eq!(
                roles,
                [RoleSpan {
                    rect: rule,
                    role: Role::Border
                }]
            );
            assert_eq!(rows.len(), usize::from(rule.height));
            for (offset, (line, glyphs, _)) in rows.iter().enumerate() {
                assert_eq!((line.x, line.y), (rule.x, rule.y + offset as u16));
                assert_eq!(
                    glyphs,
                    &(if vertical { "│" } else { "─" }).repeat(usize::from(rule.width))
                );
            }
        }
    }

    #[test]
    fn fill_only_cards_omit_both_rim_glyphs_and_roles() {
        let layout = PickerLayout::new(
            Size {
                cols: 84,
                rows: 14,
                cell_width: 9,
                cell_height: 18,
            },
            true,
        )
        .unwrap();
        let rims = [
            window::PopupRim::Fill,
            window::PopupRim::Outline,
            window::PopupRim::Fill,
        ];
        let results = layout.cards()[1].0;
        let rows = layout.rim_rows(rims);
        assert!(!rows.is_empty());
        assert!(
            rows.iter()
                .all(|(rect, _, _)| results.contains(rect.x, rect.y))
        );
        assert!(
            layout
                .rim_spans(rims)
                .iter()
                .all(|span| results.contains(span.rect.x, span.rect.y))
        );
    }
}
