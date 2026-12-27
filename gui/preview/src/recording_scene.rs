use super::{Recording, Stats};
use crate::{GridGlyph, GridImage, GridRow};
use bkpr_mobile_core::terminal_images::{Textures, Toolkit, expand_gray};
#[cfg(any(feature = "foreground", test))]
use bkpr_protocol::scene_wire::DecodedScene;
use bkpr_protocol::{
    Cell, ColorSource, CursorShape, Frame, ImageKey, ImageLayer, PixelFormat, Row,
};
use slint::{Color, Image, Model, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::rc::Rc;

/// Keeps the incremental row model, draw models and immutable texture cache alive together.
#[derive(Default)]
pub(super) struct Presenter {
    rows: Rc<VecModel<GridRow>>,
    images: Images,
}

impl Presenter {
    /// Check whether this frame needs a resource absent from both cache and wire delta.
    pub(super) fn missing_images(&self, frame: &Frame) -> bool {
        self.images.textures.missing(frame)
    }

    /// Validate all remote resources before modifying the retained frame or models.
    #[cfg(any(feature = "foreground", test))]
    pub(super) fn validate_images(&self, update: &DecodedScene) -> Result<(), String> {
        self.images.textures.validate(update)
    }

    /// Update the damaged row models and publish any changed draw list.
    pub(super) fn project(
        &mut self,
        view: &Recording<'_>,
        frame: &Frame,
        old_rows: Option<&[*const Cell]>,
        replaces_draws: bool,
        rebind: bool,
        stats: &mut Stats,
    ) {
        (stats.invalidated_rows, stats.uploaded_textures) =
            self.update_models(frame, old_rows, replaces_draws);
        self.publish(view, frame, rebind);
        if rebind {
            stats.invalidated_rows = frame.rows.len();
        }
    }

    /// Update the model backing stores without rebinding the view to them.
    pub(super) fn update_models(
        &mut self,
        frame: &Frame,
        old_rows: Option<&[*const Cell]>,
        replaces_draws: bool,
    ) -> (usize, usize) {
        let rows = self.update_rows(frame, old_rows);
        let textures = if replaces_draws {
            self.images.update_draws(frame)
        } else {
            0
        };
        (rows, textures)
    }

    /// Publish metadata, binding the backing models on the first frame or a reference switch.
    pub(super) fn publish(&self, view: &Recording<'_>, frame: &Frame, rebind: bool) {
        if rebind {
            self.rebind(view, frame);
        } else {
            publish_metadata(view, frame);
        }
    }

    /// Restore the retained models after a standalone comparison frame was displayed.
    pub(super) fn rebind(&self, view: &Recording<'_>, frame: &Frame) {
        publish_metadata(view, frame);
        view.set_grid(self.rows.clone().into());
        self.images.publish(view);
    }

    fn update_rows(&self, frame: &Frame, old_rows: Option<&[*const Cell]>) -> usize {
        let Some(old_rows) = old_rows else {
            self.rows
                .set_vec(frame.rows.iter().map(project_row).collect::<Vec<_>>());
            return frame.rows.len();
        };
        let mut changed = 0;
        for (index, (row, old)) in frame.rows.iter().zip(old_rows).enumerate() {
            if !std::ptr::eq(row.cells.as_ptr(), *old) {
                self.rows.set_row_data(index, project_row(row));
                changed += 1;
            }
        }
        changed
    }
}

fn color([r, g, b]: [u8; 3]) -> Color {
    Color::from_rgb_u8(r, g, b)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    if items.is_empty() {
        ModelRc::default()
    } else {
        ModelRc::new(VecModel::from(items))
    }
}

fn publish_metadata(view: &Recording<'_>, frame: &Frame) {
    let size = frame.size;
    view.set_columns(i32::from(size.cols));
    view.set_rows(i32::from(size.rows));
    view.set_cell_width(size.cell_width as i32);
    view.set_cell_height(size.cell_height as i32);
    view.set_explicit_caret(frame.cursor.color.is_some());
    let cursor = &frame.cursor;
    view.set_caret(color(cursor.color.unwrap_or(frame.foreground)));
    view.set_caret_visible(cursor.visible);
    view.set_caret_col(i32::from(cursor.x));
    view.set_caret_row(i32::from(cursor.y));
    let shape = match cursor.shape {
        CursorShape::Bar => "bar",
        CursorShape::Block => "block",
        CursorShape::Underline => "underline",
        CursorShape::Hollow => "hollow",
    };
    if view.get_caret_shape().as_str() != shape {
        view.set_caret_shape(shape.into());
    }
}

// Slint resolves ANSI16 per window; literals and extended colors keep their canonical RGB.
fn theme_slot(source: ColorSource, default: i32) -> i32 {
    match source {
        ColorSource::Default => default,
        ColorSource::Palette(i @ 0..=15) => i32::from(i),
        _ => -1,
    }
}

fn project_row(row: &Row) -> GridRow {
    let mut glyphs = Vec::new();
    for (col, cell) in row.cells.iter().enumerate() {
        if cell.width == 0 {
            continue;
        }
        let s = &cell.style;
        let paper = if s.inverse {
            color(s.foreground)
        } else if s.background_source == ColorSource::Default {
            Color::default()
        } else {
            color(s.background)
        };
        let text = if s.invisible { "" } else { cell.text.as_str() };
        let underline = s.underline != 0 && !s.invisible;
        let strike = s.strikethrough && !s.invisible;
        let overline = s.overline && !s.invisible;
        if (text.is_empty() || text == " ")
            && paper.alpha() == 0
            && !underline
            && !strike
            && !overline
        {
            continue;
        }
        let fg = theme_slot(s.foreground_source, 7);
        let bg = theme_slot(s.background_source, 0);
        let (ink, ink_slot, paper_slot) = if s.inverse {
            (s.background, bg, fg)
        } else {
            (s.foreground, fg, if paper.alpha() == 0 { -1 } else { bg })
        };
        glyphs.push(GridGlyph {
            col: col as i32,
            span: i32::from(cell.width),
            text: text.into(),
            paper,
            ink: color(ink),
            ink_slot,
            paper_slot,
            line_slot: theme_slot(s.underline_source, ink_slot),
            faint: s.faint,
            bold: s.bold,
            italic: s.italic,
            underline,
            strike,
            overline,
            line_color: color(if s.underline_source == ColorSource::Default {
                ink
            } else {
                s.underline_color
            }),
        });
    }
    GridRow {
        glyphs: model(glyphs),
    }
}

/// Keeps image generations as Slint images.
struct SlintImages;

impl Toolkit for SlintImages {
    type Texture = Image;

    fn copy(image: &bkpr_protocol::Image) -> Image {
        let (width, height) = (image.width, image.height);
        match image.format {
            PixelFormat::Rgb => Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
                &image.pixels,
                width,
                height,
            )),
            PixelFormat::Rgba => Image::from_rgba8(
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&image.pixels, width, height),
            ),
            PixelFormat::Gray | PixelFormat::GrayAlpha => {
                let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
                let stride = image.format.bytes_per_pixel();
                for (target, source) in out
                    .make_mut_slice()
                    .iter_mut()
                    .zip(image.pixels.chunks_exact(stride))
                {
                    *target = gray_pixel(source);
                }
                Image::from_rgba8(out)
            }
        }
    }

    fn holds(texture: &Image, image: &bkpr_protocol::Image) -> bool {
        match image.format {
            PixelFormat::Rgb => texture
                .to_rgb8()
                .is_some_and(|pixels| pixels.as_bytes() == image.pixels.as_slice()),
            PixelFormat::Rgba => texture
                .to_rgba8()
                .is_some_and(|pixels| pixels.as_bytes() == image.pixels.as_slice()),
            PixelFormat::Gray | PixelFormat::GrayAlpha => {
                let stride = image.format.bytes_per_pixel();
                texture.to_rgba8().is_some_and(|pixels| {
                    pixels
                        .as_slice()
                        .iter()
                        .copied()
                        .eq(image.pixels.chunks_exact(stride).map(gray_pixel))
                })
            }
        }
    }

    fn stride(format: PixelFormat) -> usize {
        if format == PixelFormat::Rgb { 3 } else { 4 }
    }
}

#[derive(Default)]
struct ImageLayerModel {
    draws: Rc<VecModel<GridImage>>,
    textures: Rc<VecModel<Image>>,
    keys: Vec<ImageKey>,
}

impl ImageLayerModel {
    fn set(&mut self, index: usize, key: ImageKey, pixels: &Image, draw: GridImage) {
        if let Some(old_key) = self.keys.get_mut(index) {
            if *old_key != key {
                self.textures.set_row_data(index, pixels.clone());
                *old_key = key;
            }
            if self.draws.row_data(index).as_ref() != Some(&draw) {
                self.draws.set_row_data(index, draw);
            }
        } else {
            self.keys.push(key);
            self.textures.push(pixels.clone());
            self.draws.push(draw);
        }
    }

    fn truncate(&mut self, count: usize) {
        for index in (count..self.keys.len()).rev() {
            self.draws.remove(index);
            self.textures.remove(index);
        }
        self.keys.truncate(count);
    }
}

#[derive(Default)]
struct Images {
    textures: Textures<SlintImages>,
    layers: [ImageLayerModel; 3],
}

impl Images {
    fn update_draws(&mut self, frame: &Frame) -> usize {
        let mut counts = [0; 3];
        let layers = &mut self.layers;
        let created = self.textures.draw(frame, |key, pixels, draw| {
            let layer = match draw.layer {
                ImageLayer::BelowBackground => 0,
                ImageLayer::BelowText => 1,
                ImageLayer::AboveText => 2,
            };
            let [x, y, w, h] = draw.target;
            let [source_x, source_y, source_w, source_h] = draw.source;
            // Geometry-only changes must not invalidate Slint's per-item GPU texture.
            layers[layer].set(
                counts[layer],
                key,
                pixels,
                GridImage {
                    x,
                    y,
                    w,
                    h,
                    source_x,
                    source_y,
                    source_w,
                    source_h,
                },
            );
            counts[layer] += 1;
        });
        for (layer, count) in self.layers.iter_mut().zip(counts) {
            layer.truncate(count);
        }
        created
    }

    fn publish(&self, view: &Recording<'_>) {
        let [behind, inline, overlay] = &self.layers;
        view.set_behind_textures(behind.textures.clone().into());
        view.set_inline_textures(inline.textures.clone().into());
        view.set_overlay_textures(overlay.textures.clone().into());
        view.set_behind(behind.draws.clone().into());
        view.set_inline_images(inline.draws.clone().into());
        view.set_overlays(overlay.draws.clone().into());
    }
}

fn gray_pixel(pixel: &[u8]) -> Rgba8Pixel {
    expand_gray(pixel).into()
}

#[cfg(test)]
#[path = "recording_tests.rs"]
mod tests;
