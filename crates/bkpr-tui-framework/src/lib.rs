//! Unified scene projection, damage rendering, host capability and input framing.
//! No application terminal parser or second physical output backend lives here.
#![deny(missing_docs)]

mod render;
pub use render::*;
pub mod animation;
pub mod button;
pub mod checkbox;
pub mod chord;
pub mod color;
pub mod context_menu;
pub mod decoration;
pub mod dialog;
pub mod dnd;
pub mod dropdown;
pub mod form;
pub mod graphics;
mod graphics_cache;
pub mod image_viewer;
pub mod joined;
mod joined_contour;
pub mod loading;
pub mod markdown;
pub mod metric_card;
mod navigation;
mod prepared_png;
mod raster_cache;
pub use navigation::{Navigation, NavigationRow, scrollbar_thumb};
pub mod notification;
pub mod overlay;
pub mod picker;
pub mod pixel_view;
pub mod popup;
pub mod search_list;
mod spinner;
pub use spinner::Spinner;
mod surface;
pub mod tile;
pub mod toast;
pub mod tree_guides;
pub mod window;
pub use surface::{BackgroundSpan, ForegroundSpan, RoleSpan, UiSurface};
mod theme;
pub use theme::{Role, Theme, ThemeStyles};
mod text_input;
pub use search_list::{ListMove, SearchList, SearchListIntent};
pub use text_input::{EditAction, TextInput};

/// Measure sanitized UI text in terminal cells without allocating.
///
/// Each extended grapheme cluster is measured as a whole using `unicode-width`,
/// so joined emoji, presentation selectors and combining marks share the cell
/// geometry used by [`text`], [`window::fit`] and [`TextInput::visible`].
/// This does not sanitize text or reinterpret canonical native pane cells.
pub fn text_width(value: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    value.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// Fit a borrowed caption at whole graphemes and return the number of cells used.
fn caption_prefix(value: &str, budget: u16) -> (&str, u16) {
    use unicode_segmentation::UnicodeSegmentation;
    let mut end = 0;
    let mut used = 0;
    for (start, grapheme) in value.grapheme_indices(true) {
        let width = unicode_width::UnicodeWidthStr::width(grapheme);
        if width > usize::from(budget - used) {
            break;
        }
        used += width as u16;
        end = start + grapheme.len();
    }
    (&value[..end], used)
}
