use super::{Recording, Stats};
use crate::{GridGlyph, GridImage, GridRow};
use bkpr_protocol::{
    Cell, ColorSource, CursorShape, Frame, ImageKey, ImageLayer, PixelFormat, Placement, Row,
};
use slint::{Color, Image, Model, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

/// Keeps the incremental row model, draw models and immutable texture cache alive together.
#[derive(Default)]
pub(super) struct Presenter {
    rows: Rc<VecModel<GridRow>>,
    images: Images,
}

impl Presenter {
    /// Check whether this frame needs a resource absent from both cache and wire delta.
    pub(super) fn missing_images(&self, frame: &Frame) -> bool {
        self.images.missing_resources(frame)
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
        stats.invalidated_rows = self.update_rows(frame, old_rows);
        if replaces_draws {
            stats.uploaded_textures = self.images.update_draws(frame);
        }
        if rebind {
            self.rebind(view, frame);
            stats.invalidated_rows = frame.rows.len();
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
    view.set_paper(color(frame.background));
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
        let [r, g, b] = if s.inverse {
            s.background
        } else {
            s.foreground
        };
        glyphs.push(GridGlyph {
            col: col as i32,
            span: i32::from(cell.width),
            text: text.into(),
            paper,
            ink: Color::from_argb_u8(if s.faint { 128 } else { 255 }, r, g, b),
            bold: s.bold,
            italic: s.italic,
            underline,
            strike,
            overline,
            line_color: color(s.underline_color),
        });
    }
    GridRow {
        glyphs: model(glyphs),
    }
}

const RECENT_TEXTURES: usize = 8;
const RECENT_BYTES: usize = 64 * 1024 * 1024;

struct Texture {
    pixels: Image,
    bytes: usize,
    last_drawn: u64,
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
    textures: HashMap<ImageKey, Texture>,
    epoch: u64,
    layers: [ImageLayerModel; 3],
}

fn image_key(placement: &Placement) -> ImageKey {
    ImageKey {
        id: placement.image_id,
        generation: placement.generation,
    }
}

impl Images {
    fn missing_resources(&self, frame: &Frame) -> bool {
        let incoming: HashSet<_> = frame.images.iter().map(|image| image.key()).collect();
        frame
            .placements
            .iter()
            .map(image_key)
            .any(|key| !self.textures.contains_key(&key) && !incoming.contains(&key))
    }

    fn update_draws(&mut self, frame: &Frame) -> usize {
        self.epoch += 1;
        let mut created = 0;
        let mut counts = [0; 3];
        let mut placements: Vec<_> = frame.placements.iter().collect();
        placements.sort_by_key(|placement| placement.z);
        let incoming: HashMap<_, _> = frame
            .images
            .iter()
            .map(|img| (img.key(), img.as_ref()))
            .collect();
        for p in placements {
            let key = image_key(p);
            let texture = self.textures.entry(key).or_insert_with(|| {
                created += 1;
                let pixels = incoming
                    .get(&key)
                    .expect("bundled immutable image generation");
                make_texture(pixels)
            });
            texture.last_drawn = self.epoch;
            let layer = match p.layer {
                ImageLayer::BelowBackground => 0,
                ImageLayer::BelowText => 1,
                ImageLayer::AboveText => 2,
            };
            // Geometry-only changes must not invalidate Slint's per-item GPU texture.
            self.layers[layer].set(
                counts[layer],
                key,
                &texture.pixels,
                GridImage {
                    x: anchor(p.col, frame.size.cell_width, p.offset_x),
                    y: anchor(p.row, frame.size.cell_height, p.offset_y),
                    w: clamp_int(p.width.into()),
                    h: clamp_int(p.height.into()),
                    source_x: clamp_int(p.source_x.into()),
                    source_y: clamp_int(p.source_y.into()),
                    source_w: clamp_int(p.source_width.into()),
                    source_h: clamp_int(p.source_height.into()),
                },
            );
            counts[layer] += 1;
        }
        for (layer, count) in self.layers.iter_mut().zip(counts) {
            layer.truncate(count);
        }
        self.trim_recent();
        created
    }

    fn trim_recent(&mut self) {
        let mut count = 0;
        let mut bytes = 0;
        for texture in self
            .textures
            .values()
            .filter(|texture| texture.last_drawn != self.epoch)
        {
            count += 1;
            bytes += texture.bytes;
        }
        if count <= RECENT_TEXTURES && bytes <= RECENT_BYTES {
            return;
        }
        let mut recent: Vec<_> = self
            .textures
            .iter()
            .filter_map(|(&key, texture)| {
                (texture.last_drawn != self.epoch).then_some((texture.last_drawn, key))
            })
            .collect();
        recent.sort_unstable_by_key(|&(last_drawn, _)| last_drawn);
        for (_, key) in recent {
            let texture = self.textures.remove(&key).unwrap();
            count -= 1;
            bytes -= texture.bytes;
            if count <= RECENT_TEXTURES && bytes <= RECENT_BYTES {
                break;
            }
        }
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

fn anchor(cell: i32, size: u32, offset: u32) -> i32 {
    clamp_int(i64::from(cell) * i64::from(size) + i64::from(offset))
}

fn clamp_int(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn make_texture(image: &bkpr_protocol::Image) -> Texture {
    let (w, h) = (image.width, image.height);
    let pixels = match image.format {
        PixelFormat::Rgb => Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
            &image.pixels,
            w,
            h,
        )),
        PixelFormat::Rgba => Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &image.pixels,
            w,
            h,
        )),
        PixelFormat::Gray | PixelFormat::GrayAlpha => {
            let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
            let stride = image.format.bytes_per_pixel();
            for (dst, src) in out
                .make_mut_slice()
                .iter_mut()
                .zip(image.pixels.chunks_exact(stride))
            {
                *dst = Rgba8Pixel::new(src[0], src[0], src[0], src.get(1).copied().unwrap_or(255));
            }
            Image::from_rgba8(out)
        }
    };
    Texture {
        pixels,
        bytes: w as usize
            * h as usize
            * if image.format == PixelFormat::Rgb {
                3
            } else {
                4
            },
        last_drawn: 0,
    }
}

#[cfg(test)]
#[path = "recording_tests.rs"]
mod tests;
