/// Pixels per layout point the host accepts. It reads them in millionths.
pub const SCALES: (f64, f64) = (0.02, 8.0);
/// Longest surface side the host accepts, in pixels.
pub const MAX_SIDE: u32 = 4096;

/// Where a widget may draw. Its content picks the height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    /// Width the script lays out for, in pixels.
    pub width: u32,
    /// Largest surface, in pixels. A multiple of `cell`.
    pub limit: (u32, u32),
    /// Smallest unit the caller can place, in pixels. A surface rounded up to whole cells
    /// still fits the limit and the host.
    pub cell: (u32, u32),
    /// Pixels per layout point before any shrinking or enlarging. Within `SCALES`.
    pub base: f64,
    /// Content height in layout points to assume for the first frame, which only measures.
    /// The script can see it.
    pub measure: f64,
    /// Fill the limit instead of only shrinking to fit it.
    pub enlarge: bool,
}

/// One surface of the host: its pixels, and the script's layout in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Surface {
    /// Width and height in pixels.
    pub pixels: (u32, u32),
    /// Pixels per layout point.
    pub scale: f64,
    /// Layout width in points.
    pub width: f64,
}

impl Area {
    /// The surface for content of this height in layout points, keeping its aspect.
    /// `None` when not even one cell fits.
    pub fn surface(self, height: f64) -> Option<Surface> {
        let (cell_width, cell_height) = self.cell;
        let (max_width, max_height) = self.limit;
        // The caller rounds the host pixels out to whole cells.
        let max_width = max_width.min(MAX_SIDE.checked_div(cell_width)? * cell_width);
        let max_height = max_height.min(MAX_SIDE.checked_div(cell_height)? * cell_height);
        if max_width == 0 || max_height == 0 {
            return None;
        }
        let base = self.base;
        let (width, height) = (f64::from(self.width.max(1)), (height * base).max(1.0));
        let mut fit = (f64::from(max_width) / width).min(f64::from(max_height) / height);
        if !self.enlarge {
            fit = fit.min(1.0);
        }
        let scale = (base * fit).clamp(SCALES.0, SCALES.1);
        let fit = scale / base;
        let pixels = (
            ((width * fit).round() as u32).clamp(1, max_width),
            ((height * fit).ceil() as u32).clamp(1, max_height),
        );
        Some(Surface {
            pixels,
            scale,
            width: width / base,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_wire;

    #[test]
    fn the_host_admits_every_surface() {
        assert_eq!(MAX_SIDE, host_wire::MAX_SIDE);
        for scale in [SCALES.0, SCALES.1] {
            assert!(host_wire::SCALES.contains(&(scale as f32)));
        }
        for base in [SCALES.0, 1.0, 2.625, SCALES.1] {
            let area = Area {
                width: 5000,
                limit: (9000, 7000),
                cell: (1, 1),
                base,
                measure: 432.0,
                enlarge: true,
            };
            for height in [0.0, 1.0, 432.0, 1e6] {
                let surface = area.surface(height).unwrap();
                let (width, height) = surface.pixels;
                assert!((1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height));
                assert!((SCALES.0..=SCALES.1).contains(&surface.scale));
            }
        }
    }

    #[test]
    fn a_surface_rounded_up_to_whole_cells_still_fits() {
        let (columns, rows) = (500, 250);
        let area = Area {
            width: 4096,
            limit: (columns * 13, rows * 19),
            cell: (13, 19),
            base: 19.0 / 18.0,
            measure: 4500.0,
            enlarge: true,
        };
        for height in [1.0, 4096.0 * 18.0 / 19.0, 10000.0] {
            let (width, height) = area.surface(height).unwrap().pixels;
            assert!(width.next_multiple_of(13) <= MAX_SIDE);
            assert!(height.next_multiple_of(19) <= MAX_SIDE);
        }
        let wide = Area {
            limit: (MAX_SIDE + 1, 19),
            cell: (MAX_SIDE + 1, 19),
            ..area
        };
        assert_eq!(wide.surface(100.0), None);
    }

    #[test]
    fn a_narrow_place_keeps_the_layout_and_shrinks_the_picture() {
        // A 376 point column at 2.625 pixels a point, laid out for 400 points.
        let area = Area {
            width: 1050,
            limit: (987, 1134),
            cell: (1, 1),
            base: 2.625,
            measure: 432.0,
            enlarge: false,
        };
        let surface = area.surface(200.0).unwrap();
        assert_eq!(surface.width, 400.0);
        assert_eq!(surface.pixels, (987, 494));
    }
}
