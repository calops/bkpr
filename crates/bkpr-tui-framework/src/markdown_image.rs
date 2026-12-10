//! Inline image slots share the scene's aspect fitting and attachment controls.
use crate::image_viewer::{Alignment, fit_placement};
use bkpr_protocol::{Frame, Image};
use std::{ops::Range, sync::Arc};

/// One resolved image's display rows within a Markdown layout.
#[derive(Debug)]
pub struct IllustrationBlock {
    /// Index in the document's image references.
    pub image: usize,
    /// Complete image and caption extent, including rows outside the viewport.
    pub rows: Range<usize>,
}

/// Width-specific inline image geometry, independent of decorative presentation.
#[derive(Clone, Copy)]
pub struct Illustration {
    columns: u16,
    image_rows: u16,
    images_supported: bool,
}

impl Illustration {
    /// Reserve a bounded preview and the standard three-row attachment caption.
    /// Without image support, retain one alt-text row and the caption's actions.
    pub fn new(columns: u16, images_supported: bool) -> Self {
        Self {
            columns,
            image_rows: if images_supported {
                columns.div_ceil(4).clamp(1, 12)
            } else {
                1
            },
            images_supported,
        }
    }

    /// Total rows, including the shared attachment caption and controls.
    pub fn height(self) -> usize {
        usize::from(self.image_rows + crate::tile::Dimensions::HEIGHT)
    }

    /// Caption origin relative to the image's unclipped top-left corner.
    pub fn caption_origin(self, (x, y): (u16, i32)) -> (u16, i32) {
        (x, y + i32::from(self.image_rows))
    }

    /// Paint an alt-text fallback without spilling outside the history viewport.
    pub fn placeholder(
        self,
        frame: &mut Frame,
        theme: &crate::Theme,
        origin: (u16, i32),
        clip: crate::Rect,
        label: &str,
    ) {
        let Ok(y) = u16::try_from(origin.1) else {
            return;
        };
        if !clip.contains(origin.0, y) {
            return;
        }
        let label = crate::window::fit(label, self.columns.min(clip.x + clip.width - origin.0));
        super::paint_run(
            frame,
            theme,
            origin.0,
            y,
            super::Run {
                text: &label,
                style: super::Style::default(),
                source: None,
            },
            Some(crate::Role::Muted),
        );
    }

    /// Mount immutable preview pixels at the original, possibly scrolled origin.
    /// The compositor clips without changing scale or retaining another raster.
    pub fn mount(self, frame: &mut Frame, image: &Arc<Image>, origin: (i32, i32)) -> bool {
        if !self.images_supported {
            return false;
        }
        let Some(placement) = fit_placement(
            image,
            frame.size,
            origin,
            (self.columns, self.image_rows),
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

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{PixelFormat, Size};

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
        let illustration = Illustration::new(size.cols, true);
        let mut frame = crate::graphics_frame(size);
        assert!(illustration.mount(&mut frame, &image, (0, 0)));
        assert!(illustration.mount(&mut frame, &image, (0, -2)));
        assert_eq!(frame.images.len(), 1);
        assert!(Arc::ptr_eq(&frame.images[0], &image));
        let first = &frame.placements[0];
        let second = &frame.placements[1];
        assert_eq!((first.width, first.height), (second.width, second.height));
        assert_eq!(first.row - second.row, 2);
        assert!(!Illustration::new(size.cols, false).mount(&mut frame, &image, (0, 0)));
    }

    #[test]
    fn unsupported_images_keep_alt_text_clipped_to_the_history() {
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
        Illustration::new(6, false).placeholder(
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
