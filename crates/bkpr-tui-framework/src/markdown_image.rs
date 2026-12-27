//! Inline image slots share the scene's aspect fitting without attachment-card policy.
use crate::image_viewer::{Alignment, place_extent};
use crate::pixel_view::aspect_fit;
use bkpr_protocol::{Frame, Image};
use std::{ops::Range, sync::Arc};

/// Pixel availability of one authorized inline image reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IllustrationImage {
    /// Authorized reference whose pixels are not ready; reserve the full-width fallback slot.
    Pending,
    /// Loaded original pixels and dimensions.
    Sized {
        /// Original image width in pixels.
        width: u32,
        /// Original image height in pixels.
        height: u32,
    },
    /// Full-width content of its own height, never sharing a row with an image.
    Block {
        /// Rows to reserve, at least one.
        rows: u16,
    },
}

/// One resolved image's placement within a Markdown layout.
#[derive(Debug)]
pub struct IllustrationBlock {
    /// Index in the document's image references.
    pub image: usize,
    /// Complete image extent, including rows outside the viewport.
    pub rows: Range<usize>,
    /// Horizontal slot within the message's content width.
    pub columns: Range<u16>,
    fitted: Option<(u32, u32)>,
    illustration: Illustration,
}

impl IllustrationBlock {
    pub(super) fn new(
        illustration: Illustration,
        image: usize,
        columns: Range<u16>,
        rows: Range<usize>,
        fitted: Option<(u32, u32)>,
    ) -> Self {
        Self {
            image,
            rows,
            columns,
            fitted,
            illustration,
        }
    }

    fn column_width(&self) -> u16 {
        self.columns.end.saturating_sub(self.columns.start)
    }

    /// Paint an alt-text fallback inside this image's columns without spilling outside the viewport.
    pub fn placeholder(
        &self,
        frame: &mut Frame,
        theme: &crate::Theme,
        origin: (u16, i32),
        clip: crate::Rect,
        label: &str,
    ) {
        let x = origin.0.saturating_add(self.columns.start);
        let Ok(y) = u16::try_from(origin.1) else {
            return;
        };
        if !clip.contains(x, y) {
            return;
        }
        let available = clip.x.saturating_add(clip.width).saturating_sub(x);
        let label = crate::window::fit(label, self.column_width().min(available));
        super::paint_run(
            frame,
            theme,
            x,
            y,
            super::Run {
                text: &label,
                style: super::Style::default(),
                source: None,
                hyperlink: None,
            },
            Some(crate::Role::Muted),
        );
    }

    /// Mount immutable preview pixels at the original, possibly scrolled origin.
    /// The compositor clips without changing scale or retaining another raster.
    pub fn mount(&self, frame: &mut Frame, image: &Arc<Image>, origin: (i32, i32)) -> bool {
        if !self.illustration.images_supported {
            return false;
        }
        let Some(fitted) = self.fitted else {
            return false;
        };
        let Some(left) = origin.0.checked_add(i32::from(self.columns.start)) else {
            return false;
        };
        let Some(placement) = place_extent(
            image,
            frame.size,
            (left, origin.1),
            (self.column_width(), self.illustration.image_rows),
            fitted,
            Alignment::Center,
            0,
        ) else {
            return false;
        };
        if !frame.images.iter().any(|entry| Arc::ptr_eq(entry, image)) {
            frame.images.push(Arc::clone(image));
        }
        frame.placements.push(placement);
        true
    }
}

/// Width-specific inline image geometry, independent of decorative presentation.
#[derive(Clone, Copy, Debug)]
pub struct Illustration {
    columns: u16,
    image_rows: u16,
    cell_width: u32,
    cell_height: u32,
    images_supported: bool,
}

impl Illustration {
    /// Reserve a bounded image row, or one alt-text row without image support.
    /// Cell dimensions determine the narrow slot width inside the image row.
    pub fn new(columns: u16, cell_width: u32, cell_height: u32, images_supported: bool) -> Self {
        Self {
            columns,
            image_rows: if images_supported {
                columns.div_ceil(4).clamp(1, 12)
            } else {
                1
            },
            cell_width,
            cell_height,
            images_supported,
        }
    }

    /// Rows occupied by one inline image row, excluding separate attachment cards.
    pub fn height(self) -> usize {
        usize::from(self.image_rows)
    }

    /// One fitted pixel extent within the full inline box and its rounded column slot.
    pub(crate) fn slot(self, image: IllustrationImage) -> (u16, Option<(u32, u32)>) {
        let IllustrationImage::Sized { width, height } = image else {
            return (self.columns, None);
        };
        if !self.images_supported
            || width == 0
            || height == 0
            || self.cell_width == 0
            || self.cell_height == 0
            || self.columns == 0
        {
            return (self.columns, None);
        }
        let Some(available_width) = u32::from(self.columns).checked_mul(self.cell_width) else {
            return (self.columns, None);
        };
        let Some(available_height) = u32::from(self.image_rows).checked_mul(self.cell_height)
        else {
            return (self.columns, None);
        };
        let Some((fit_width, fit_height)) =
            aspect_fit((width, height), (available_width, available_height))
        else {
            return (self.columns, None);
        };
        let columns = fit_width.div_ceil(self.cell_width);
        (
            u16::try_from(columns)
                .unwrap_or(self.columns)
                .clamp(1, self.columns),
            Some((fit_width, fit_height)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{PixelFormat, Size};

    fn block(
        illustration: Illustration,
        image: usize,
        columns: Range<u16>,
        rows: Range<usize>,
        fitted: Option<(u32, u32)>,
    ) -> IllustrationBlock {
        IllustrationBlock::new(illustration, image, columns, rows, fitted)
    }

    #[test]
    fn inline_images_scroll_without_rescaling_or_copying_resources() {
        let size = Size {
            cols: 30,
            rows: 20,
            cell_width: 9,
            cell_height: 20,
        };
        let image = Arc::new(Image {
            id: 1,
            generation: 1,
            width: 80,
            height: 40,
            format: PixelFormat::Rgba,
            pixels: vec![0; 80 * 40 * 4],
            source: None,
        });
        let illustration = Illustration::new(size.cols, size.cell_width, size.cell_height, true);
        let rows = illustration.height();
        let (columns, fitted) = illustration.slot(IllustrationImage::Sized {
            width: image.width,
            height: image.height,
        });
        assert_eq!(columns, size.cols);
        let illustration_block = block(illustration, 0, 0..columns, 0..rows, fitted);
        let mut frame = crate::graphics_frame(size);
        assert!(illustration_block.mount(&mut frame, &image, (0, 0)));
        assert!(illustration_block.mount(&mut frame, &image, (0, -2)));
        assert_eq!(frame.images.len(), 1);
        assert!(Arc::ptr_eq(&frame.images[0], &image));
        let first = &frame.placements[0];
        let second = &frame.placements[1];
        assert_eq!((first.width, first.height), (second.width, second.height));
        assert_eq!(first.row - second.row, 2);
        let unsupported = Illustration::new(size.cols, size.cell_width, size.cell_height, false);
        let unsupported_block = block(unsupported, 0, 0..size.cols, 0..unsupported.height(), None);
        assert!(!unsupported_block.mount(&mut frame, &image, (0, 0)));
    }

    #[test]
    fn packed_images_keep_the_original_fitted_extent() {
        let size = Size {
            cols: 60,
            rows: 20,
            cell_width: 10,
            cell_height: 20,
        };
        let image = Arc::new(Image {
            id: 1,
            generation: 1,
            width: 109,
            height: 2400,
            format: PixelFormat::Rgba,
            pixels: vec![0; 109 * 2400 * 4],
            source: None,
        });
        let illustration = Illustration::new(size.cols, size.cell_width, size.cell_height, true);
        let (slot, fitted) = illustration.slot(IllustrationImage::Sized {
            width: image.width,
            height: image.height,
        });
        assert_eq!(slot, 1);
        assert_eq!(fitted, Some((10, 240)));
        let illustration_block = block(illustration, 0, 0..slot, 0..illustration.height(), fitted);
        let mut frame = crate::graphics_frame(size);
        assert!(illustration_block.mount(&mut frame, &image, (0, 0)));
        assert_eq!(
            (frame.placements[0].width, frame.placements[0].height),
            (10, 240)
        );
    }

    #[test]
    fn unsupported_images_keep_alt_text_clipped_to_the_history() {
        let illustration = Illustration::new(6, 9, 20, false);
        let illustration_block = block(illustration, 0, 0..6, 0..illustration.height(), None);
        let size = Size {
            cols: 20,
            rows: 5,
            cell_width: 9,
            cell_height: 20,
        };
        let mut frame = crate::blank(size);
        let clip = crate::Rect {
            x: 3,
            y: 1,
            width: 6,
            height: 3,
        };
        illustration_block.placeholder(
            &mut frame,
            &crate::Theme::default(),
            (3, 1),
            clip,
            "Cafe\u{301} 界 illustration",
        );
        let row: String = frame.rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(row.starts_with("   Cafe\u{301}"));
        assert!(
            frame.rows[1].cells[9..]
                .iter()
                .all(|cell| cell.text.trim().is_empty())
        );
    }
}
