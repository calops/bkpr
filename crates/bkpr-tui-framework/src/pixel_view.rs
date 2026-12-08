//! Aspect-fit geometry and worker-side tiles for live pixel surfaces.

use crate::{
    ColorProbe, HitMap, PaletteOverride, PreparedTransport, Rect, Surface, SurfaceContent,
    graphics_frame,
};
use anyhow::{Result, ensure};
use bkpr_protocol::{Frame, Image, ImageLayer, PixelFormat, Placement, Size};
use std::{ops::Range, sync::Arc};

const TILE: u32 = 128;
const MAX_RGBA_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn aspect_fit(source: (u32, u32), bounds: (u32, u32)) -> Option<(u32, u32)> {
    let (sw, sh) = source;
    let (bw, bh) = bounds;
    if sw == 0 || sh == 0 || bw == 0 || bh == 0 {
        return None;
    }
    let height = u64::from(bw) * u64::from(sh);
    let width = u64::from(bh) * u64::from(sw);
    Some(if height <= width {
        (bw, (height / u64::from(sw)).max(1) as u32)
    } else {
        ((width / u64::from(sh)).max(1) as u32, bh)
    })
}

/// The exact centered image rectangle in a cell viewport, before scene occlusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fit {
    viewport: Size,
    source: (u32, u32),
    origin: (u32, u32),
    extent: (u32, u32),
}

impl Fit {
    /// Fit at the viewport's physical pixel metrics. Reject empty, overflowing or
    /// over-budget geometry instead of changing the source or silently reducing fidelity.
    pub fn new(source: (u32, u32), viewport: Size) -> Option<Self> {
        let width = u32::from(viewport.cols).checked_mul(viewport.cell_width)?;
        let height = u32::from(viewport.rows).checked_mul(viewport.cell_height)?;
        let extent = aspect_fit(source, (width, height))?;
        let tile_count = u64::from(extent.0.div_ceil(TILE)) * u64::from(extent.1.div_ceil(TILE));
        if tile_count > crate::MAX_IMAGES as u64
            || u64::from(extent.0) * u64::from(extent.1) > MAX_RGBA_BYTES / 4
        {
            return None;
        }
        Some(Self {
            viewport,
            source,
            origin: ((width - extent.0) / 2, (height - extent.1) / 2),
            extent,
        })
    }

    /// View-local cell extent and metrics against which the tiles were rasterized.
    pub fn viewport(self) -> Size {
        self.viewport
    }

    /// Map an exact view-local destination pixel to the source pixel it samples.
    /// Letterbox pixels have no mapping. The caller must check scene occlusion.
    pub fn source_pixel(self, x: u32, y: u32) -> Option<(u32, u32)> {
        let (x, y) = (x.checked_sub(self.origin.0)?, y.checked_sub(self.origin.1)?);
        (x < self.extent.0 && y < self.extent.1).then(|| {
            (
                sample(x, self.source.0, self.extent.0),
                sample(y, self.source.1, self.extent.1),
            )
        })
    }

    /// Map a view-local cell's center; does not infer a finer pointer position.
    pub fn source_cell(self, col: u16, row: u16) -> Option<(u32, u32)> {
        if col >= self.viewport.cols || row >= self.viewport.rows {
            return None;
        }
        let (cw, ch) = (self.viewport.cell_width, self.viewport.cell_height);
        self.source_pixel(u32::from(col) * cw + cw / 2, u32::from(row) * ch + ch / 2)
    }

    fn tile_grid(self) -> (u32, u32) {
        (self.extent.0.div_ceil(TILE), self.extent.1.div_ceil(TILE))
    }
}

// Nearest-neighbor sampling at destination pixel centers. Use one integer map
// for rasterization, inverse hit coordinates and damage, including tile seams.
fn sample(pixel: u32, source: u32, extent: u32) -> u32 {
    let center = 2 * u64::from(pixel) + 1;
    ((center * u64::from(source)) / (2 * u64::from(extent))) as u32
}

fn affected_axis(source_range: Range<u32>, source: u32, extent: u32) -> Range<u32> {
    let lower_bound = |edge| {
        let (mut lo, mut hi) = (0, extent);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if sample(mid, source, extent) < edge {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    };
    lower_bound(source_range.start)..lower_bound(source_range.end)
}

/// Worker-owned invalidation for one pixel fit. Tracks at most one flag per tile,
/// regardless of how many source updates arrive before the next presentation.
pub struct TileDamage {
    fit: Fit,
    columns: u32,
    dirty: Vec<bool>,
}

impl TileDamage {
    /// Start with a complete baseline pending for this fit.
    pub fn new(fit: Fit) -> Self {
        let (columns, rows) = fit.tile_grid();
        Self {
            fit,
            columns,
            dirty: vec![true; (columns * rows) as usize],
        }
    }

    /// Invalidate the tiles that sample any pixel in these half-open source ranges.
    /// Out-of-source ranges are clipped and empty ranges have no effect.
    pub fn damage(&mut self, x: Range<u32>, y: Range<u32>) {
        let x = affected_axis(x, self.fit.source.0, self.fit.extent.0);
        let y = affected_axis(y, self.fit.source.1, self.fit.extent.1);
        if x.is_empty() || y.is_empty() {
            return;
        }
        for row in y.start / TILE..y.end.div_ceil(TILE) {
            let offset = row * self.columns;
            self.dirty
                [(offset + x.start / TILE) as usize..(offset + x.end.div_ceil(TILE)) as usize]
                .fill(true);
        }
    }

    /// Consume pending damage using the latest complete packed RGB or RGBA
    /// framebuffer. Run on a worker: this allocates and compresses changed tiles.
    /// The caller must supply a new generation for every published batch within
    /// the surface's resource scope. Invalid pixel layouts leave damage pending.
    pub fn rasterize(
        &mut self,
        pixels: &[u8],
        format: PixelFormat,
        generation: u64,
    ) -> Result<Vec<ChangedTile>> {
        let channels = format.bytes_per_pixel();
        let (sw, sh) = self.fit.source;
        let stride = (sw as usize).checked_mul(channels);
        ensure!(
            matches!(format, PixelFormat::Rgb | PixelFormat::Rgba)
                && stride.and_then(|stride| stride.checked_mul(sh as usize)) == Some(pixels.len()),
            "invalid packed RGB(A) framebuffer"
        );
        let stride = stride.expect("validated stride");
        let fit = self.fit;
        let (cw, ch) = (fit.viewport.cell_width, fit.viewport.cell_height);
        let mut tiles = Vec::new();
        for (index, dirty) in self.dirty.iter_mut().enumerate() {
            if !std::mem::take(dirty) {
                continue;
            }
            let x = index as u32 % self.columns * TILE;
            let y = index as u32 / self.columns * TILE;
            let width = TILE.min(fit.extent.0 - x);
            let height = TILE.min(fit.extent.1 - y);
            let mut tile = Vec::with_capacity(width as usize * height as usize * channels);
            if fit.extent.0 == sw {
                let columns = x as usize * channels..(x + width) as usize * channels;
                for dy in y..y + height {
                    let row = sample(dy, sh, fit.extent.1) as usize * stride;
                    tile.extend_from_slice(&pixels[row + columns.start..row + columns.end]);
                }
            } else {
                let mut offsets = [0; TILE as usize];
                let offsets = &mut offsets[..width as usize];
                for (dx, offset) in offsets.iter_mut().enumerate() {
                    *offset = sample(x + dx as u32, sw, fit.extent.0) as usize * channels;
                }
                for dy in y..y + height {
                    let row = sample(dy, sh, fit.extent.1) as usize * stride;
                    let pixels = &pixels[row..row + stride];
                    for &offset in offsets.iter() {
                        tile.extend_from_slice(&pixels[offset..offset + channels]);
                    }
                }
            }
            let (left, top) = (fit.origin.0 + x, fit.origin.1 + y);
            let id = index as u32 + 1;
            let image = Arc::new(Image {
                id,
                generation,
                width,
                height,
                format,
                pixels: tile,
                source: None,
            });
            tiles.push(ChangedTile {
                index,
                transport: PreparedTransport::compress(&image),
                image,
                placement: Placement {
                    image_id: id,
                    generation,
                    placement_id: id,
                    col: (left / cw) as i32,
                    row: (top / ch) as i32,
                    offset_x: left % cw,
                    offset_y: top % ch,
                    width,
                    height,
                    source_x: 0,
                    source_y: 0,
                    source_width: width,
                    source_height: height,
                    layer: ImageLayer::BelowText,
                    z: -1,
                },
            });
        }
        Ok(tiles)
    }
}

/// Replacement for one tile in a fitted view. Transfers the new immutable
/// image and its optional precompressed terminal payload to the compositor.
pub struct ChangedTile {
    index: usize,
    image: Arc<Image>,
    placement: Placement,
    transport: Option<PreparedTransport>,
}

/// Retained scene for a fitted live pixel surface. Mount as an ordinary
/// [`crate::Surface`] so scene clipping and the physical writer handle overlays.
pub struct View {
    fit: Fit,
    tile_count: usize,
    frame: Frame,
}

impl View {
    /// Begin a view for a new fit. Apply its complete baseline before mounting it.
    pub fn new(fit: Fit) -> Self {
        let (columns, rows) = fit.tile_grid();
        let tile_count = (columns * rows) as usize;
        let mut frame = graphics_frame(fit.viewport);
        frame.images.reserve_exact(tile_count);
        frame.placements.reserve_exact(tile_count);
        Self {
            fit,
            tile_count,
            frame,
        }
    }

    /// Geometry of the retained image, before other scene surfaces occlude it.
    pub fn fit(&self) -> Fit {
        self.fit
    }

    /// Mount as an opaque scene surface, using the observed host background for
    /// letterboxing. A missing baseline or changed metrics do not paint old pixels.
    pub fn surface<'a>(
        &'a self,
        id: &'a str,
        body: Rect,
        screen: Size,
        host: &ColorProbe,
    ) -> Option<Surface<'a>> {
        if self.frame.images.len() != self.tile_count
            || body.width == 0
            || body.height == 0
            || body.size(screen) != self.fit.viewport
        {
            return None;
        }
        Some(Surface {
            id,
            rect: body,
            frame: &self.frame,
            palette: Some(PaletteOverride {
                background: host.background,
                foreground: host.foreground,
                palette: &[],
                preserve_ansi: 0,
            }),
            content: SurfaceContent::LivePixels,
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
        })
    }

    /// Resolve a cell center against the submitted scene containing this view.
    /// Rejects letterboxing and cells covered by another surface. The caller
    /// still owns overlay capture and source/attachment generation checks.
    pub fn source_at(&self, id: &str, hits: &HitMap, col: u16, row: u16) -> Option<(u32, u32)> {
        let (cover, rect) = hits.cell_cover(col, row)?;
        if cover != id
            || self.frame.images.len() != self.tile_count
            || (rect.width, rect.height) != (self.fit.viewport.cols, self.fit.viewport.rows)
        {
            return None;
        }
        self.fit.source_cell(col - rect.x, row - rect.y)
    }

    /// Apply tiles in slot order. After the baseline, later batches may replace
    /// individual slots. Returns newly registered transports in `transports`.
    ///
    /// Panics if a tile skips an uninitialized slot.
    pub fn apply(&mut self, tiles: Vec<ChangedTile>, transports: &mut Vec<PreparedTransport>) {
        for tile in tiles {
            if tile.index == self.frame.images.len() {
                self.frame.images.push(tile.image);
                self.frame.placements.push(tile.placement);
            } else {
                self.frame.images[tile.index] = tile.image;
                self.frame.placements[tile.index] = tile.placement;
            }
            transports.extend(tile.transport);
        }
    }
}
