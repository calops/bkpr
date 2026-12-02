use super::{GridGlyph, GridImage, Recording};
use bkpr_protocol::{ColorSource, CursorShape, ImageLayer, PixelFormat, scene_wire};
use slint::{Color, Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

fn color([r, g, b]: [u8; 3]) -> Color {
    Color::from_rgb_u8(r, g, b)
}

fn texture(image: &bkpr_protocol::Image) -> Image {
    let (w, h) = (image.width, image.height);
    match image.format {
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
    }
}

pub(super) fn install(view: Recording<'_>) {
    if view.get_columns() != 0 {
        return;
    }
    let mut scene = None;
    scene_wire::decode(include_bytes!("../fixtures/terminal-frame.bin"))
        .expect("valid bundled recording")
        .apply(&mut 0, &mut scene)
        .expect("standalone recorded frame");
    let frame = scene.expect("frame snapshot");
    let size = frame.size;
    view.set_columns(i32::from(size.cols));
    view.set_rows(i32::from(size.rows));
    view.set_cell_width(size.cell_width as i32);
    view.set_cell_height(size.cell_height as i32);
    view.set_paper(color(frame.background));
    let cursor = frame.cursor;
    view.set_caret(color(cursor.color.unwrap_or(frame.foreground)));
    view.set_caret_visible(cursor.visible);
    view.set_caret_col(i32::from(cursor.x));
    view.set_caret_row(i32::from(cursor.y));
    view.set_caret_shape(
        match cursor.shape {
            CursorShape::Bar => "bar",
            CursorShape::Block => "block",
            CursorShape::Underline => "underline",
            CursorShape::Hollow => "hollow",
        }
        .into(),
    );
    let mut glyphs = Vec::new();
    for (row, line) in frame.rows.into_iter().enumerate() {
        for (col, cell) in line.cells.into_iter().enumerate() {
            if cell.width == 0 {
                continue;
            }
            let s = cell.style;
            let paper = if s.inverse {
                color(s.foreground)
            } else if s.background_source == ColorSource::Default {
                Color::default()
            } else {
                color(s.background)
            };
            let ink = if s.inverse {
                s.background
            } else {
                s.foreground
            };
            let text = if s.invisible { "" } else { cell.text.as_str() };
            if (text.is_empty() || text == " ")
                && paper.alpha() == 0
                && s.underline == 0
                && !s.overline
                && !s.strikethrough
            {
                continue;
            }
            glyphs.push(GridGlyph {
                col: col as i32,
                row: row as i32,
                span: i32::from(cell.width),
                text: text.into(),
                paper,
                ink: Color::from_argb_u8(if s.faint { 128 } else { 255 }, ink[0], ink[1], ink[2]),
                bold: s.bold,
                italic: s.italic,
                underline: s.underline != 0 && !s.invisible,
                strike: s.strikethrough && !s.invisible,
                overline: s.overline && !s.invisible,
                line_color: color(s.underline_color),
            });
        }
    }
    view.set_glyphs(super::rows(glyphs));
    let textures: Vec<_> = frame
        .images
        .iter()
        .map(|img| (img.key(), texture(img)))
        .collect();
    let mut layers = [Vec::new(), Vec::new(), Vec::new()];
    let mut draws = frame.placements;
    draws.sort_by_key(|p| p.z);
    for p in draws {
        let (_, image) = textures
            .iter()
            .find(|(k, _)| k.id == p.image_id && k.generation == p.generation)
            .expect("inline recorded resource");
        let layer = match p.layer {
            ImageLayer::BelowBackground => 0,
            ImageLayer::BelowText => 1,
            ImageLayer::AboveText => 2,
        };
        layers[layer].push(GridImage {
            pixels: image.clone(),
            x: p.col * size.cell_width as i32 + p.offset_x as i32,
            y: p.row * size.cell_height as i32 + p.offset_y as i32,
            w: p.width as i32,
            h: p.height as i32,
            source_x: p.source_x as i32,
            source_y: p.source_y as i32,
            source_w: p.source_width as i32,
            source_h: p.source_height as i32,
        });
    }
    let [behind, inline, overlays] = layers;
    view.set_behind(super::rows(behind));
    view.set_inline_images(super::rows(inline));
    view.set_overlays(super::rows(overlays));
}
