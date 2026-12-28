//! Page views. Each page reads [`AppState`] and maps gestures to model intents.

pub mod catalog;
pub mod chat;
pub mod modals;
pub mod pane;
pub mod scenes;
pub mod settings;
pub mod usage;
pub mod workspaces;

use crate::app::{AppState, ScrollPlace};
use crate::back::BackLayer;
use crate::fonts::block_line;
use crate::motion;
use crate::theme::{self, Palette};
use crate::ui::{
    Blur, announced, back_button, glass_capsule, host_label, page_scroll, page_title, sans,
};
use rune::{El, col, row, text};

/// Heights of the system bars that what a page scrolls passes under, in points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bars {
    /// Status bar.
    pub top: f32,
    /// Navigation bar, or 0 while the software keyboard covers it.
    pub bottom: f32,
}

/// Least height between the insets for a page to scroll under the bars. In less, Rune shrinks
/// `scroll_margin` and would leave the focused field under one.
const BARS_ROOM: f32 = 160.0;

/// Safe-area and keyboard insets of the window, in points.
#[derive(Clone, Copy, Debug, Default)]
pub struct Insets {
    /// Status bar.
    pub top: f32,
    /// Right cutout.
    pub right: f32,
    /// Navigation bar or software keyboard.
    pub bottom: f32,
    /// Left cutout.
    pub left: f32,
    /// Usable width between the side cutouts.
    pub width: f32,
    /// Usable height between the status bar and the navigation bar or keyboard.
    pub height: f32,
    /// The system bars above and below that height, or none in a window with little room.
    pub bars: Bars,
    /// Side margin of page content at this width.
    pub gutter: f32,
    /// Width of page content between its gutters.
    pub column: f32,
    /// Whether the window is short enough for tighter rows.
    pub compact: bool,
}

impl Insets {
    /// Insets of a `(width, height)` window with `[top, right, bottom, left]` under system bars
    /// and cutouts, and `keyboard` points under the software keyboard. Both count from the edge.
    pub fn new(
        [top, right, bar, left]: [f32; 4],
        keyboard: f32,
        (width, height): (f32, f32),
    ) -> Self {
        let bottom = bar.max(keyboard);
        let width = (width - left - right).max(0.0);
        let height = (height - top - bottom).max(0.0);
        let bars = if height < BARS_ROOM {
            Bars::default()
        } else {
            Bars {
                top,
                bottom: if keyboard > bar { 0.0 } else { bar },
            }
        };
        let gutter = theme::gutter(width);
        Self {
            top,
            right,
            bottom,
            left,
            width,
            height,
            bars,
            gutter,
            compact: height < 630.0,
            column: (width.min(COLUMN) - 2.0 * gutter).max(0.0),
        }
    }
}

/// Widest content column.
pub(crate) const COLUMN: f32 = 574.0;

/// `page` in the room between `insets`, which is all a page lays out in. Only what it scrolls in a
/// [`page_scroll`] or [`crate::ui::under_bars`] also shows under the system bars.
pub fn framed(page: El, insets: Insets) -> El {
    col().pr(insets.right).pl(insets.left).child(
        col()
            .w_full()
            .h_full()
            .min_h(0.0)
            .clip_rounded(0.0)
            .pt(insets.top)
            .pb(insets.bottom)
            .child(page.w_full().h_full().min_h(0.0)),
    )
}

/// A scrolling page column at `place`'s saved offset, with padding above and below its rows.
pub(crate) fn scene(
    key: &'static str,
    place: ScrollPlace,
    insets: Insets,
    [top, bottom]: [f32; 2],
    children: Vec<El>,
    p: &Palette,
) -> El {
    let column = col()
        .padding(insets.gutter)
        .pt(top)
        .pb(bottom)
        .gap(13.0)
        .children(children);
    let follow = move |viewport: El| {
        viewport.on_scroll_offset_state(move |s: &mut AppState, at, tx| {
            s.scrolled(place, key, at, tx);
        })
    };
    page_scroll(key, COLUMN, column, insets.bars, p, follow).mount_whole()
}

/// The page's back button, drawn over its content at the start of a centred column at most
/// `column` points wide.
pub fn pinned_back(
    label: &str,
    column: f32,
    p: &Palette,
    back: impl Fn(&mut AppState) + 'static,
) -> El {
    let back = back_button(label, p, Blur::Own, back);
    col()
        .items_center()
        .pin(Some(0.0), Some(theme::BACK_INSET), Some(0.0), None)
        .child(
            row()
                .w_full()
                .max_w(column)
                .px(theme::BACK_INSET)
                .child(back),
        )
}

/// The single control beside a catalog heading.
pub(super) enum CatalogControl {
    /// Back to Sessions, at the start of a nested heading.
    Back(El),
    /// Settings, at the end of the Sessions heading.
    Settings(El),
}

impl CatalogControl {
    /// A Back action that only closes the page it was drawn for.
    pub(super) fn back(s: &AppState, p: &Palette) -> Self {
        Self::Back(back_button(
            "Back to sessions",
            p,
            Blur::Own,
            s.closes(BackLayer::Page),
        ))
    }
}

/// A status shown in the catalog heading without changing its layout.
pub(super) enum CatalogStatus<'a> {
    /// The retained catalog cannot reach its host or hosts.
    Offline(&'a str),
    /// A brief status of a creation requested from the current visit.
    Creation(&'a str),
}

/// The permanent area above the catalog viewport for the title, connection context and control.
pub(super) fn catalog_header(
    title: &str,
    control: CatalogControl,
    host: Option<String>,
    status: Option<CatalogStatus<'_>>,
    scale: f32,
    insets: Insets,
    p: &Palette,
) -> El {
    let (leading, trailing) = match control {
        CatalogControl::Back(button) => (Some(button), None),
        CatalogControl::Settings(button) => (None, Some(button)),
    };
    let nested = leading.is_some();
    let font = sans(12.0 * scale, 600.0);
    let status = status.map(|status| {
        let (key, caption) = match status {
            CatalogStatus::Offline(caption) => ("offline-status", caption),
            CatalogStatus::Creation(caption) => ("creation-status", caption),
        };
        announced(
            text(caption.to_owned())
                .key(key)
                .role("status")
                .label(caption.to_owned())
                .font(font)
                .color(p.secondary)
                .min_w(0.0)
                .truncate(),
        )
    });
    let meta = row()
        .w_full()
        .h(block_line(&font).max(16.0))
        .gap(8.0)
        .center_y();
    let meta = if let Some(host) = host {
        meta.child(host_label(host, p).key("catalog-host").max_w_frac(0.5))
            .child(row().grow(1.0).min_w(0.0).children(status))
    } else {
        meta.children(status)
    };
    col()
        .key("page-header")
        .w_full()
        .items_center()
        .mount_whole()
        .pt(if nested {
            theme::BACK_INSET
        } else {
            insets.gutter
        })
        .shrink_by(0.0)
        .child(
            row()
                .w_full()
                .max_w(COLUMN)
                .px(insets.gutter)
                .min_h(theme::GLASS_HEIGHT)
                .gap(10.0)
                .center_y()
                .children(leading)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(page_title(title, nested, p))
                        .child(meta),
                )
                .children(trailing),
        )
}

/// A catalog whose heading remains outside its scroll viewport and whose footer holds only actions.
pub(super) fn catalog_page(
    key: &'static str,
    place: ScrollPlace,
    insets: Insets,
    header: El,
    children: Vec<El>,
    action: Option<El>,
    p: &Palette,
) -> El {
    let list = Insets {
        bars: Bars {
            top: 0.0,
            ..insets.bars
        },
        ..insets
    };
    col()
        .w_full()
        .h_full()
        .child(header)
        .child(scene(
            key,
            place,
            list,
            [8.0, theme::GLASS_HEIGHT + 30.0],
            children,
            p,
        ))
        .children(action.map(|action| {
            col()
                .items_center()
                .key("floating")
                .pin(Some(0.0), None, Some(0.0), Some(16.0))
                .child(
                    row()
                        .w_full()
                        .max_w(COLUMN)
                        .px(insets.gutter)
                        .justify_end()
                        .child(action),
                )
        }))
}

/// A status sentence on glass.
pub fn catalog_status(message: impl Into<String>, p: &Palette) -> El {
    announced(
        glass_capsule(p)
            .key("catalog-status")
            .w_full()
            .max_w(390.0)
            .px(12.0)
            .py(8.0)
            .child(
                text(message.into())
                    .font(sans(13.0, 400.0))
                    .color(p.ink)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap_anywhere(),
            ),
    )
}

/// The chat toast: an ink capsule with a dismiss cross, above the bottom inset. It
/// rises 8 points and fades in, and leaves the same way.
pub fn toast(s: &AppState, p: &Palette, insets: Insets) -> Option<El> {
    let (occurrence, message) = s.model.toast()?;
    let bottom = insets.bottom
        + if s.model.page == crate::model::Page::Chat {
            96.0
        } else {
            80.0
        };
    let capsule = row()
        .key("toast-capsule")
        .role("status")
        .label(message)
        .w_full()
        .max_w(280.0)
        .h(40.0)
        .radius(20.0)
        .fill(p.toast_face())
        .shadow(
            3.0,
            10.0,
            rune::Color::BLACK.alpha(if p.dark { 0.5 } else { 0.24 }),
        )
        .pl(40.0)
        .pr(8.0)
        .center_y()
        .child(
            text(message)
                .font(sans(13.0, 600.0))
                .color(p.canvas)
                .truncate()
                .grow(1.0)
                .min_w(0.0)
                .align(rune::Align::Center),
        )
        .child(
            row()
                .key("dismiss-toast")
                .role("button")
                .label("Dismiss notification")
                .focusable(true)
                .size(32.0, 32.0)
                .radius(16.0)
                .center()
                .on_press(move |s: &mut AppState| s.model.dismiss_toast(occurrence))
                .child(
                    text("×")
                        .font(sans(18.0, 400.0))
                        .color(p.canvas.alpha(0.82)),
                ),
        );
    Some(motion::feedback(
        row()
            .key(format!("toast-{occurrence}"))
            .pin(Some(12.0), None, Some(12.0), Some(bottom))
            .justify_center()
            .child(capsule),
        motion::rise(8.0),
    ))
}
