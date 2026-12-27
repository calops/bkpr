//! The production type system: Android's Roboto Flex, DejaVu Sans Mono for monospace interface text
//! and JetBrains Mono Nerd Font for the terminal only.
//!
//! `build.rs` bundles the same font files the Slint app embeds; their licenses ship in
//! `assets/licenses`. Line heights are the fonts' natural ones (ascent plus descent), as Slint
//! lays text out, instead of Rune's 1.25 default.

use rune::{Family, OpticalSize, TextStyle};

/// Bundled faces.
pub const FILES: &[&[u8]] = &[
    include_bytes!(concat!(env!("OUT_DIR"), "/DejaVuSansMono.ttf")),
    include_bytes!(concat!(env!("OUT_DIR"), "/DejaVuSansMono-Bold.ttf")),
    include_bytes!(concat!(
        env!("OUT_DIR"),
        "/JetBrainsMonoNerdFontMono-Regular.ttf"
    )),
    include_bytes!(concat!(
        env!("OUT_DIR"),
        "/JetBrainsMonoNerdFontMono-Bold.ttf"
    )),
    // Android has Roboto Flex; a desktop build must not depend on what the host installed.
    #[cfg(not(target_os = "android"))]
    include_bytes!(concat!(env!("OUT_DIR"), "/DejaVuSans.ttf")),
    #[cfg(not(target_os = "android"))]
    include_bytes!(concat!(env!("OUT_DIR"), "/DejaVuSans-Bold.ttf")),
];

/// CSS family lists for sans and monospace text. The sans slot is what Slint's
/// font matching picks on Android, Roboto Flex, whose widths differ from Roboto's; the terminal
/// face supplies private-use file glyphs neither covers.
pub const FAMILIES: (&str, &str) = (
    "Roboto Flex, Roboto, DejaVu Sans, sans-serif, JetBrainsMono Nerd Font Mono",
    "DejaVu Sans Mono, JetBrainsMono Nerd Font Mono",
);

/// Roboto Flex's natural line height relative to its size.
const SANS_LINE: f32 = 1.171_875;
/// DejaVu Sans Mono's natural line height relative to its size.
const MONO_LINE: f32 = 1.164_062_5;
/// JetBrains Mono's column advance relative to its size.
const TERMINAL_ADVANCE: f32 = 0.6;

/// Terminal font size in points (Slint `TerminalFont.size`).
pub const TERMINAL_SIZE: f32 = 14.0;
/// Terminal cell in points before rounding up to device pixels (Slint `TerminalFont`).
const TERMINAL_CELL: (f32, f32) = (9.0, 20.0);

/// Sans text at `size` points and `weight`, with the font's default optical size as Slint draws it.
pub fn sans(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
        .lh(sans_line(size))
        .optical_sizing(OpticalSize::FontDefault)
}

/// Line height of [`sans`] text at `size` points.
pub fn sans_line(size: f32) -> f32 {
    size * SANS_LINE
}

/// Monospace interface text at `size` points and `weight`.
pub fn mono(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).mono().lh(size * MONO_LINE)
}

/// Height of one line set in `style`, on the whole points Slint lays a text block out in.
pub fn block_line(style: &TextStyle) -> f32 {
    style.line_height.ceil()
}

/// One terminal cell: whole device pixels, so rows and columns never blur or drift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellMetrics {
    /// Column width in device pixels.
    pub width_px: u32,
    /// Row height in device pixels.
    pub height_px: u32,
    /// Device pixels per point.
    pub scale: f32,
}

impl CellMetrics {
    /// The cell of a display with `scale` device pixels per point.
    pub fn new(scale: f32) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let pixels = |points: f32| (points * scale).ceil().clamp(1.0, 256.0) as u32;
        Self {
            width_px: pixels(TERMINAL_CELL.0),
            height_px: pixels(TERMINAL_CELL.1),
            scale,
        }
    }

    /// Column width in points.
    pub fn width(&self) -> f32 {
        self.width_px as f32 / self.scale
    }

    /// Row height in points.
    pub fn height(&self) -> f32 {
        self.height_px as f32 / self.scale
    }

    /// One device pixel in points.
    pub fn pixel(&self) -> f32 {
        1.0 / self.scale
    }

    /// Terminal text whose advance fills exactly one column.
    pub fn style(&self) -> TextStyle {
        TextStyle::new(TERMINAL_SIZE, 400.0)
            .family(Family::Named("JetBrainsMono Nerd Font Mono"))
            .tracking(self.width() - TERMINAL_SIZE * TERMINAL_ADVANCE)
            .lh(self.height())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_round_up_to_device_pixels() {
        let cell = CellMetrics::new(2.625);
        assert_eq!((cell.width_px, cell.height_px), (24, 53));
        assert_eq!(
            (
                CellMetrics::new(1.0).width(),
                CellMetrics::new(1.0).height()
            ),
            (9.0, 20.0)
        );
        assert_eq!(CellMetrics::new(f32::NAN), CellMetrics::new(1.0));
    }
}
