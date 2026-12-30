//! Provider usage: Summary tiles in the workspace overview and the quota details that grow from
//! one of them.

use super::Insets;
use crate::app::AppState;
use crate::back::BackLayer;
use crate::fonts::block_line;
use crate::glass_plan::Layer;
use crate::icons;
use crate::model::Usage;
use crate::motion::{self, Travel};
use crate::theme::{self, Palette};
use crate::ui::{
    action_surface, begins, body, divider, icon_pill, panel, pill, sans, scroll_view, section_title,
};
use bkpr_mobile_core::usage::{
    Brand, UsageAccountRow, UsageLevel, UsageLimitState, UsageRequirementRow, UsageWindowRow,
};
use rune::{Align, Color, Curve, El, col, icon, row, text};
use std::time::Duration;

const GAP: f32 = 8.0;
const TILE_HEIGHT: f32 = 52.0;
const TILE_INSET: f32 = 11.0;
const LOGO: f32 = 30.0;
/// Narrowest tile before the grid drops a column.
const TILE_MINIMUM: f32 = 112.0;

/// Where the tiles sit in a grid `width` points wide.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tiles {
    columns: usize,
    width: f32,
}

impl Tiles {
    fn new(width: f32) -> Self {
        let columns = ((width + GAP) / (TILE_MINIMUM + GAP)).clamp(2.0, 4.0) as usize;
        Self {
            columns,
            width: ((width - (columns - 1) as f32 * GAP) / columns as f32).max(0.0),
        }
    }

    /// The tile at `index` as `[x, y, width, height]` from the grid's corner.
    fn rect(&self, index: usize) -> [f32; 4] {
        [
            (index % self.columns) as f32 * (self.width + GAP),
            (index / self.columns) as f32 * (TILE_HEIGHT + GAP),
            self.width,
            TILE_HEIGHT,
        ]
    }
}

/// How long a closed card stays painted: the navigation pace and a margin.
const CLOSE_SECONDS: f64 = 0.35;

/// The quota details as painted: which tile they grow from, and their last travel back into it
/// after the model has closed them. Which account that tile shows is the model's to resolve.
#[derive(Debug, Default)]
pub struct UsageCard {
    shown: Option<usize>,
    /// Height of the whole details as laid out; unknown until their first layout, when the card
    /// still has the tile's bounds.
    height: Option<f32>,
    closing: bool,
    closing_since: Option<f64>,
    /// How far a Back gesture had already carried the card when it closed.
    carried: f32,
    /// Tells one opening's elements from the last one's.
    opening: u64,
}

impl UsageCard {
    /// Present the details at the tile now showing their exact account: `open`, or on their way
    /// back into it, already `progress` of the way when a Back gesture closed them. Without such
    /// a tile they vanish at once.
    pub fn follow(&mut self, tile: Option<usize>, open: bool, progress: f32) {
        let Some(tile) = tile else {
            return self.retire();
        };
        let moved = self.shown != Some(tile);
        if !open {
            // A card that has already arrived stays gone.
            if self.shown.is_none() {
                return;
            }
            if !self.closing || moved {
                // A tile that moves under a closing card is a new way to go.
                self.carried = if self.closing { 0.0 } else { progress };
                self.closing_since = None;
            }
            self.shown = Some(tile);
            self.closing = true;
            return;
        }
        if self.shown.is_none() || (self.closing && moved) {
            self.retire();
            self.opening += 1;
        }
        self.shown = Some(tile);
        self.closing = false;
        self.closing_since = None;
    }

    /// The tile a closed card is on its way to. When it changes the commit must animate, or the
    /// card jumps there.
    pub fn closing_tile(&self) -> Option<usize> {
        self.shown.filter(|_| self.closing)
    }

    /// Drop the card at once.
    pub fn retire(&mut self) {
        *self = Self {
            opening: self.opening,
            ..Self::default()
        };
    }

    /// Drop a closed card that has arrived at its tile, which it does at once under
    /// `reduced_motion`. Returns whether the view changed and how long to wait before asking again.
    pub fn poll(&mut self, clock: f64, reduced_motion: bool) -> (bool, Option<Duration>) {
        if !self.closing {
            return (false, None);
        }
        let left = CLOSE_SECONDS - (clock - *self.closing_since.get_or_insert(clock));
        if reduced_motion || left <= 0.0 {
            self.retire();
            return (true, None);
        }
        (false, Some(Duration::from_secs_f64(left)))
    }

    /// How far the card has grown out of its tile, and the curve it changes on.
    fn openness(&self, travel: Travel) -> (f32, Curve) {
        if self.closing {
            (0.0, motion::finish(self.carried))
        } else if self.height.is_none() {
            (0.0, theme::NAVIGATION)
        } else {
            (1.0 - travel.held().unwrap_or(0.0), travel.settling())
        }
    }
}

fn ink(window: &UsageWindowRow, quiet: bool, p: &Palette) -> Color {
    match (window.level, window.native_limit) {
        _ if quiet => p.muted,
        (_, UsageLimitState::Limited) | (UsageLevel::Danger, _) => p.error,
        (UsageLevel::Warning, _) => p.amber,
        (UsageLevel::Normal, _) => p.green,
        (UsageLevel::Unknown, _) => p.muted,
    }
}

/// The retained usage tiles and version requirements, or nothing to show.
pub(super) fn grid(s: &AppState, usage: &Usage, p: &Palette, insets: Insets) -> Option<El> {
    let projection = usage.projection.as_ref()?;
    if projection.accounts.is_empty() && projection.requirements.is_empty() {
        return None;
    }
    let cached = !usage.current;
    let mut block = col().key("usage").w_full().gap(GAP);
    if !projection.accounts.is_empty() {
        let tiles = Tiles::new(insets.column);
        let rows = projection.accounts.chunks(tiles.columns).enumerate();
        block = block.child(
            col()
                .key("usage-tiles")
                .w_full()
                .gap(GAP)
                .drawn_rect_into(&s.usage_grid)
                .children(rows.map(|(line, accounts)| {
                    row()
                        .gap(GAP)
                        .children(accounts.iter().enumerate().map(|(column, account)| {
                            let index = line * tiles.columns + column;
                            tile(index, account, usage.open == Some(index), cached, tiles, p)
                        }))
                })),
        );
    }
    Some(
        block.children(
            projection
                .requirements
                .iter()
                .enumerate()
                .map(|(index, row)| requirement(index, row, cached, p)),
        ),
    )
}

/// Usage errors and empty results belong below the cards; a new watch doesn't move the cards.
pub(super) fn notice(usage: &Usage, p: &Palette) -> Option<El> {
    let message = match (&usage.projection, &usage.error) {
        (Some(_), Some(error)) => format!("Cached observations · {error}"),
        (None, Some(error)) => error.clone(),
        (Some(projection), None) if projection.accounts.is_empty() => {
            "No usage reported by native harnesses".into()
        }
        _ => return None,
    };
    Some(body(message, 13.0, p.secondary).key("usage-notice"))
}

fn tile(
    index: usize,
    account: &UsageAccountRow,
    current: bool,
    cached: bool,
    tiles: Tiles,
    p: &Palette,
) -> El {
    let quiet = cached || account.muted;
    let count = account.windows.len();
    let gap = if count > 4 { 3.0 } else { 4.0 };
    let lines = count.max(1) as f32;
    let height = ((TILE_HEIGHT - 2.0 * TILE_INSET - (lines - 1.0) * gap) / lines).clamp(2.0, 6.0);
    let width = (tiles.width - 2.0 * TILE_INSET - LOGO - 10.0).max(0.0);
    let mut bars = col().w(width).gap(gap).justify_center();
    if account.windows.is_empty() {
        bars = bars.child(unreported(width, p));
    }
    let content = row()
        .w(tiles.width)
        .h(TILE_HEIGHT)
        .px(TILE_INSET)
        .gap(10.0)
        .center_y()
        .radius(theme::CARD_RADIUS)
        .fill(if current { p.hover } else { p.pill_tint })
        .child(logo(account, quiet, p))
        .child(
            bars.children(
                account
                    .windows
                    .iter()
                    .map(|window| bar(window, quiet, width, height, p)),
            ),
        );
    action_surface(
        content,
        &format!("usage-tile-{index}"),
        &account.summary,
        true,
        p,
        move |s: &mut AppState| {
            s.act(|model| {
                model.open_usage(Some(index));
            })
        },
    )
}

/// The provider's mark, or its monogram, inside the account's identity ring.
fn logo(account: &UsageAccountRow, quiet: bool, p: &Palette) -> El {
    let ring = usize::try_from(account.accent)
        .ok()
        .map(|index| [p.accent, p.info, p.secondary][index % 3]);
    let tint = if quiet { p.muted } else { p.ink };
    let size = LOGO * if ring.is_some() { 0.62 } else { 0.86 };
    let mark = match account.brand {
        Brand::Claude => icon(&icons::CLAUDE, size).color(tint),
        Brand::Openai => icon(&icons::OPENAI, size).color(tint),
        Brand::Opencode => icons::opencode(size, p.dark).opacity(if quiet { 0.5 } else { 1.0 }),
        Brand::None => text(account.monogram.clone())
            .font(sans(LOGO * 0.5, 700.0))
            .color(tint),
    };
    let disc = row()
        .size(LOGO, LOGO)
        .radius(LOGO / 2.0)
        .center()
        .a11y_hidden()
        .child(mark);
    match ring {
        Some(color) => disc.border(2.0, color),
        None => disc,
    }
}

/// One quota: a filled gauge for a known share, one solid section per banked reset left, an
/// outline without a known share, and an error rim when the provider reports a limit.
fn bar(window: &UsageWindowRow, quiet: bool, width: f32, height: f32, p: &Palette) -> El {
    const SECTION_GAP: f32 = 2.0;
    let limited = window.native_limit == UsageLimitState::Limited;
    let sections = window.counted.then(|| window.sections.max(0) as f32);
    let banked = sections.is_some_and(|count| count > 0.0);
    let known = window.show_gauge || window.counted;
    let solid = |width: f32, color: Color| {
        rune::el()
            .w(width)
            .h(height)
            .radius(height.min(width) / 2.0)
            .fill(color)
    };
    let mut track = row().w(width).h(height).radius(height / 2.0);
    if known && !banked {
        track = track.fill(p.rule);
    }
    if limited || !known {
        track = track.border(1.0, if limited && !quiet { p.error } else { p.muted });
    }
    let section_ink = match (quiet, limited) {
        (true, _) => p.muted,
        (false, true) => p.error,
        (false, false) => p.info,
    };
    match sections {
        Some(count) if banked => {
            let each = (width - (count - 1.0) * SECTION_GAP) / count;
            if each >= 2.0 {
                track
                    .gap(SECTION_GAP)
                    .children((0..count as usize).map(|_| solid(each, section_ink)))
            } else {
                track.child(solid(width, section_ink))
            }
        }
        None if window.show_gauge && window.fraction > 0.0 => track.child(solid(
            (width * window.fraction.clamp(0.0, 1.0)).max(height),
            ink(window, quiet, p),
        )),
        _ => track,
    }
}

/// An account without reported windows: a dotted line instead of a gauge.
fn unreported(width: f32, p: &Palette) -> El {
    row().gap(4.0).children(
        (0..(width / 7.0).max(1.0) as usize)
            .map(|_| rune::el().size(3.0, 4.0).radius(1.5).fill(p.muted)),
    )
}

fn requirement(index: usize, row_: &UsageRequirementRow, cached: bool, p: &Palette) -> El {
    let quiet = cached || row_.muted;
    row()
        .key(format!("requirement-{index}"))
        .w_full()
        .gap(8.0)
        .items_start()
        .child(icon(&icons::WARNING, 16.0).color(if quiet { p.muted } else { p.amber }))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(body(
                    row_.message.clone(),
                    13.0,
                    if quiet { p.muted } else { p.ink },
                ))
                .child(fine_print(&row_.source, 11.0, p.muted)),
        )
}

/// Body copy of mostly one line. The quotas stack many such blocks, where the mean rounding of
/// `body` adds up to a visible drift, so each takes the rounding of a single line.
fn fine_print(label: &str, size: f32, color: Color) -> El {
    let font = sans(size, 400.0);
    let rounding = block_line(&font) - font.line_height;
    text(label.to_owned())
        .font(font)
        .color(color)
        .pb(rounding)
        .wrap_anywhere()
}

/// The open tile's quota names, amounts and deadlines, grown from the tile over a frosted page: the card's four bounds travel between the tile's and its own, clipping
/// the details, which keep their full size. Outside taps, the close button and Back close it.
pub fn details(s: &AppState, p: &Palette, insets: Insets) -> Option<El> {
    let usage = &s.model.visit()?.usage;
    let projection = usage.projection.as_ref()?;
    let index = s.usage_card.shown?;
    let account = projection.accounts.get(index)?;
    let cached = !usage.current;
    let start = usize::try_from(account.sources_start).unwrap_or(0);
    let count = usize::try_from(account.sources_count).unwrap_or(0);
    let sources = projection.details.get(start..start + count).unwrap_or(&[]);
    let mut titles = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(section_title(account.provider.clone(), p));
    if !usage.sources && !account.account.is_empty() {
        titles = titles.child(body(account.account.clone(), 13.0, p.secondary));
    }
    let mut content = col().padding(14.0).pt(10.0).gap(10.0).child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(logo(account, cached || account.muted, p))
            .child(titles)
            .child(
                icon_pill(
                    "close-usage",
                    &icons::CANCEL,
                    "Close quota details",
                    true,
                    p,
                    close,
                )
                .autofocus(),
            ),
    );
    if !usage.sources {
        content = content.child(fine_print(&account.source, 12.0, p.muted));
    }
    let width = (insets.width - 2.0 * theme::DIALOG_MARGIN).clamp(0.0, 380.0);
    // The card's padding and the rows' own inset, which keeps them clear of the scroll thumb.
    let bar_width = (width - 28.0 - 10.0).max(0.0);
    let mut rows = col().w_full().px(5.0).gap(12.0);
    if usage.sources {
        for (index, source) in sources.iter().enumerate() {
            if index > 0 {
                rows = rows.child(divider(p));
            }
            rows = rows.child(account_detail(source, cached, true, bar_width, p));
        }
    } else {
        rows = rows.child(account_detail(account, cached, false, bar_width, p));
    }
    content = content.child(scroll_view("usage-rows", f32::MAX, rows, p));
    if count > 1 || usage.sources {
        let caption = if usage.sources {
            "Show summary".to_owned()
        } else {
            format!("Show {count} original observations")
        };
        content = content.child(pill(
            "usage-sources",
            None,
            &caption,
            false,
            true,
            p,
            |s: &mut AppState| s.act(|model| model.toggle_usage_sources()),
        ));
    }
    let origin = s.usage_grid.get();
    let [x, y, tile_width, tile_height] = Tiles::new(insets.column).rect(index);
    let tile = [origin[0] + x, origin[1] + y];
    let margin = theme::DIALOG_MARGIN;
    let top = insets.top + margin;
    let bottom = insets.top + insets.height - margin;
    let room = (bottom - top).max(0.0);
    let height = s.usage_card.height.unwrap_or(tile_height).min(room);
    let left = (insets.left + margin).max(tile[0].min(insets.left + insets.width - margin - width));
    let upper = top.max(tile[1].min(bottom - height));

    let travel = s.travel(BackLayer::Usage);
    let (openness, curve) = s.usage_card.openness(travel);
    let between = |tile: f32, open: f32| tile + (open - tile) * openness;
    let content = content
        .key("usage-content")
        .w(width)
        .max_h(room)
        .shrink_by(0.0)
        .opacity(((openness - 0.35) / 0.65).clamp(0.0, 1.0))
        .opacity_motion(curve)
        .on_layout_tx(|s: &mut AppState, [_, _, _, height], tx| {
            // The first layout only measured: the card now sets off from its tile.
            if s.usage_card.height.replace(height).is_none() {
                tx.animated();
            }
        });
    // The face, rim and shadow fade apart from the details and outside their clip.
    let face = panel(p)
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .opacity(openness)
        .opacity_motion(curve);
    let card = col()
        .key("usage-details")
        .pin(Some(left), Some(upper), None, None)
        .animated_width(between(tile_width, width), curve)
        .animated_height(between(tile_height, height), curve)
        .offset(
            between(tile[0], left) - left,
            between(tile[1], upper) - upper,
        )
        .offset_motion(curve)
        .on_background_press(|_: &mut AppState| {})
        .child(face)
        .child(
            col()
                .w_full()
                .h_full()
                .min_h(0.0)
                .clip_rounded(theme::CARD_RADIUS)
                .child(content),
        );
    let mut backdrop = rune::el()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.glass_face(p.backdrop))
        .opacity(openness)
        .opacity_motion(curve);
    if let Some(blur) = p.backdrop() {
        backdrop = backdrop.backdrop_blur(blur);
    }
    let overlay = col()
        .key(format!("usage-overlay-{}", s.usage_card.opening))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .transition(motion::route_underneath())
        .children(begins(Layer::Cover, p).map(|e| e.opacity(openness).opacity_motion(curve)))
        .child(backdrop)
        .child(card);
    let overlay = motion::follows(overlay, travel);
    Some(if s.usage_card.closing {
        overlay.inert()
    } else {
        overlay.modal(false, close).on_background_press(close)
    })
}

fn close(s: &mut AppState) {
    s.act(|model| {
        model.open_usage(None);
    });
}

fn account_detail(
    account: &UsageAccountRow,
    cached: bool,
    heading: bool,
    width: f32,
    p: &Palette,
) -> El {
    let quiet = cached || account.muted;
    let mut block = col().w_full().gap(10.0);
    if heading {
        let mut titles = col().w_full().gap(2.0);
        if !account.account.is_empty() {
            titles =
                titles.child(body(account.account.clone(), 14.0, p.ink).font(sans(14.0, 600.0)));
        }
        block = block.child(titles.child(fine_print(&account.source, 12.0, p.muted)));
    }
    block
        .child(fine_print(&account.status, 12.0, p.secondary))
        .children(
            account
                .windows
                .iter()
                .map(|window| window_detail(window, quiet, width, p)),
        )
}

fn window_detail(window: &UsageWindowRow, quiet: bool, width: f32, p: &Palette) -> El {
    let clock = if window.reset.is_empty() {
        &window.expiry
    } else {
        &window.reset
    };
    let timing = [clock.as_str(), window.age.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let limited = window.native_limit == UsageLimitState::Limited;
    let line = |label: &str, color| (!label.is_empty()).then(|| fine_print(label, 12.0, color));
    col()
        .key(format!("window-{}", window.id))
        .w_full()
        .gap(4.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .items_start()
                .child(
                    body(window.label.clone(), 15.0, p.ink)
                        .font(sans(15.0, 600.0))
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    text(window.value.clone())
                        .font(sans(15.0, 600.0))
                        .align(Align::End)
                        .color(if quiet || !window.show_gauge {
                            p.secondary
                        } else {
                            ink(window, false, p)
                        }),
                ),
        )
        .child(bar(window, quiet, width, 6.0, p).key("quota-bar"))
        .child(fine_print(&window.amounts, 12.0, p.secondary))
        .children(line(&timing, p.secondary))
        .children(limited.then(|| {
            fine_print(
                "Limited by provider",
                12.0,
                if quiet { p.muted } else { p.error },
            )
            .font(sans(12.0, 600.0))
        }))
        .children(line(&window.duration, p.muted))
        .children(line(&window.scope, p.muted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_keep_between_two_and_four_columns() {
        assert_eq!(Tiles::new(292.0).columns, 2);
        assert_eq!(Tiles::new(354.0).columns, 3);
        assert_eq!(Tiles::new(900.0).columns, 4);
        let tiles = Tiles::new(292.0);
        assert_eq!(tiles.rect(3), [150.0, 60.0, 142.0, 52.0]);
    }
}
