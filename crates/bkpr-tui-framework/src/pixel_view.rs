//! Aspect-fit geometry and lossless worker uploads for live pixel surfaces.

use crate::{
    ColorProbe, HitMap, PaletteOverride, PreparedTransport, Rect, Surface, SurfaceContent,
    graphics_frame,
};
use anyhow::{Result, ensure};
use bkpr_protocol::{Frame, Image, ImageKey, ImageLayer, PixelFormat, Placement, Size};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    sync::Arc,
};

mod bands;
#[cfg(test)]
mod tests;

use bands::{Bands, Relayout, Upload};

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
        let (width, height) = viewport.pixel_extent()?;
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

    /// Size of the source picture, in pixels.
    pub fn source(self) -> (u32, u32) {
        self.source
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

    pub(crate) fn tile_grid(self) -> (u32, u32) {
        (self.extent.0.div_ceil(TILE), self.extent.1.div_ceil(TILE))
    }

    pub(crate) fn stock_placements(self) -> impl Iterator<Item = Placement> {
        let (columns, rows) = self.tile_grid();
        (0..columns * rows).map(move |index| {
            let (x, y) = (index % columns * TILE, index / columns * TILE);
            let patch = Patch {
                x,
                y,
                width: TILE.min(self.extent.0 - x),
                height: TILE.min(self.extent.1 - y),
            };
            let id = index + 1;
            self.place(ImageKey { id, generation: 0 }, id, patch, (x, y))
        })
    }

    fn place(self, image: ImageKey, id: u32, patch: Patch, origin: (u32, u32)) -> Placement {
        let (cw, ch) = (self.viewport.cell_width, self.viewport.cell_height);
        let (left, top) = (self.origin.0 + patch.x, self.origin.1 + patch.y);
        Placement {
            image_id: image.id,
            generation: image.generation,
            placement_id: id,
            col: (left / cw) as i32,
            row: (top / ch) as i32,
            offset_x: left % cw,
            offset_y: top % ch,
            width: patch.width,
            height: patch.height,
            source_x: patch.x - origin.0,
            source_y: patch.y - origin.1,
            source_width: patch.width,
            source_height: patch.height,
            layer: ImageLayer::BelowText,
            z: -1,
        }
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

/// Worker-owned invalidation and immutable upload planning for one fitted view.
/// Pending source changes are coalesced without retaining additional frames.
pub struct TileDamage {
    fit: Fit,
    columns: u32,
    dirty: Vec<bool>,
    bands: Option<Bands>,
    format: Option<PixelFormat>,
    fixed: bool,
    compacting: bool,
}

impl TileDamage {
    /// Start with a complete baseline pending for this fit.
    pub fn new(fit: Fit) -> Self {
        let (columns, rows) = fit.tile_grid();
        Self {
            fit,
            columns,
            bands: Bands::new(fit),
            format: None,
            dirty: vec![true; (columns * rows) as usize],
            fixed: false,
            compacting: false,
        }
    }

    /// Select fixed tiles under shared presentation pressure. Entering fixed
    /// mode schedules a complete replacement; leaving it does not damage pixels.
    pub fn set_fixed(&mut self, fixed: bool) {
        if !std::mem::replace(&mut self.fixed, fixed) && fixed {
            self.compacting = true;
            self.dirty.fill(true);
        }
    }

    /// Invalidate the complete fit after reconstructing from an older publication.
    pub fn invalidate(&mut self) {
        self.dirty.fill(true);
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
            if let Some(bands) = &mut self.bands {
                bands.slab(row as usize).damage(&y);
            }
        }
    }

    /// Prepare one ordered update from the latest complete packed RGB or RGBA image.
    /// Run on the worker; it rasterizes and losslessly compresses immutable pixels.
    ///
    /// Supply a unique generation per publication. A format change rebuilds the frame.
    /// No sampled damage returns `None`; invalid pixels leave damage pending.
    pub fn rasterize(
        &mut self,
        pixels: &[u8],
        format: PixelFormat,
        generation: u64,
    ) -> Result<Option<PixelUpdate>> {
        let channels = format.bytes_per_pixel();
        let (sw, sh) = self.fit.source;
        let stride = (sw as usize).checked_mul(channels);
        ensure!(
            matches!(format, PixelFormat::Rgb | PixelFormat::Rgba)
                && stride.and_then(|stride| stride.checked_mul(sh as usize)) == Some(pixels.len()),
            "invalid packed RGB(A) framebuffer"
        );
        let raster = Raster {
            fit: self.fit,
            pixels,
            stride: stride.expect("validated stride"),
            format,
            generation,
        };
        let format_changed = self.format.replace(format).is_some_and(|old| old != format);
        if format_changed {
            self.dirty.fill(true);
        }
        let mut tiles = Vec::new();
        if !self.rasterize_dirty(&raster, format_changed || self.fixed, &mut tiles) {
            // The exact slab still doesn't fit. Discard only unpublished work.
            tiles.clear();
            self.dirty.fill(true);
            ensure!(
                self.rasterize_dirty(&raster, true, &mut tiles),
                "tiled framebuffer exceeded its reservation"
            );
        }
        let layout = self
            .bands
            .as_mut()
            .and_then(|bands| bands.layout(self.fit, !tiles.is_empty(), self.compacting));
        self.compacting = false;
        Ok((!tiles.is_empty()).then_some(PixelUpdate {
            tiles,
            layout,
            generation,
        }))
    }

    fn rasterize_dirty(
        &mut self,
        raster: &Raster<'_>,
        force_tiles: bool,
        tiles: &mut Vec<ChangedTile>,
    ) -> bool {
        let channels = raster.format.bytes_per_pixel();
        let ceiling = 2 * self.fit.extent.0 as usize * self.fit.extent.1 as usize * channels;
        let mut live = self.bands.as_ref().map_or(0, Bands::live_bytes);
        let first_band = self.dirty.len();
        for (row, dirty) in self.dirty.chunks_mut(self.columns as usize).enumerate() {
            if !dirty.contains(&true) {
                continue;
            }
            let top = row as u32 * TILE;
            let height = TILE.min(self.fit.extent.1 - top);
            let mut slab = self.bands.as_mut().map(|bands| bands.slab(row));
            let other = live - slab.as_ref().map_or(0, |slab| slab.live_bytes());
            let available = ceiling.saturating_sub(other);
            let plan = slab.as_mut().map_or(Upload::Tiles, |slab| {
                slab.plan(dirty, channels, available, force_tiles)
            });
            if let Upload::Band(y) = plan {
                let patch = Patch {
                    x: 0,
                    y: y.start,
                    width: self.fit.extent.0,
                    height: y.end - y.start,
                };
                let tile = raster.patch(first_band + row, patch);
                slab.as_mut().expect("a band has a slab").record(&tile);
                tiles.push(tile);
                dirty.fill(false);
            } else {
                let rebuild = plan == Upload::Rebuild;
                for (column, changed) in dirty.iter_mut().enumerate() {
                    if !std::mem::take(changed) && !rebuild {
                        continue;
                    }
                    let x = column as u32 * TILE;
                    let patch = Patch {
                        x,
                        y: top,
                        width: TILE.min(self.fit.extent.0 - x),
                        height,
                    };
                    let tile = raster.patch(row * self.columns as usize + column, patch);
                    if let Some(slab) = &mut slab {
                        slab.record(&tile);
                    }
                    tiles.push(tile);
                }
            }
            if let Some(slab) = slab {
                live = other + slab.live_bytes();
                if !force_tiles && live > ceiling {
                    return false;
                }
            }
        }
        live <= ceiling
    }
}

/// Immutable image changes for one fitted view at one completed source generation.
pub struct PixelUpdate {
    tiles: Vec<ChangedTile>,
    layout: Option<Relayout>,
    generation: u64,
}

impl PixelUpdate {
    /// Uncompressed bytes in the published tiles, including pixels outside the damage.
    pub fn tile_bytes(&self) -> usize {
        self.tiles.iter().map(|tile| tile.image.pixels.len()).sum()
    }
}

/// Shared immutable crops from one complete native-size pixel publication.
pub struct Complete {
    fit: Fit,
    generation: u64,
    images: Vec<Arc<Image>>,
    placements: Vec<Placement>,
}

impl Complete {
    /// Ordered resource generation of these exact complete pixels.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reconstruct tightly packed source pixels. Run on the observation worker;
    /// this reads only the captured generation, never a partial network update.
    pub fn packed(self) -> (PixelFormat, Vec<u8>) {
        let format = self.images[0].format;
        let channels = format.bytes_per_pixel();
        let stride = self.fit.extent.0 as usize * channels;
        let mut pixels = vec![0; stride * self.fit.extent.1 as usize];
        let images: HashMap<_, _> = self
            .images
            .iter()
            .map(|image| (image.key(), image))
            .collect();
        let (origin_x, origin_y) = self.fit.origin;
        for p in &self.placements {
            let image = images[&ImageKey {
                id: p.image_id,
                generation: p.generation,
            }];
            let image_stride = image.width as usize * channels;
            let x = p.col as u32 * self.fit.viewport.cell_width + p.offset_x - origin_x;
            let y = p.row as u32 * self.fit.viewport.cell_height + p.offset_y - origin_y;
            let width = p.width as usize * channels;
            let source = p.source_y as usize * image_stride + p.source_x as usize * channels;
            let target = y as usize * stride + x as usize * channels;
            for row in 0..p.height as usize {
                let source = source + row * image_stride;
                let target = target + row * stride;
                pixels[target..target + width]
                    .copy_from_slice(&image.pixels[source..source + width]);
            }
        }
        (format, pixels)
    }
}

#[derive(Clone, Copy)]
struct Patch {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct ChangedTile {
    index: usize,
    patch: Patch,
    image: Arc<Image>,
    transport: Option<PreparedTransport>,
}

struct Raster<'a> {
    fit: Fit,
    pixels: &'a [u8],
    stride: usize,
    format: PixelFormat,
    generation: u64,
}

impl Raster<'_> {
    fn patch(&self, index: usize, patch: Patch) -> ChangedTile {
        let Patch {
            x,
            y,
            width,
            height,
        } = patch;
        let Self {
            fit,
            pixels,
            stride,
            format,
            generation,
        } = *self;
        let channels = format.bytes_per_pixel();
        let (sw, sh) = fit.source;
        let mut tile = Vec::with_capacity(width as usize * height as usize * channels);
        if width == sw && fit.extent == fit.source {
            tile.extend_from_slice(&pixels[y as usize * stride..(y + height) as usize * stride]);
        } else if fit.extent.0 == sw {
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
        let image = Arc::new(Image {
            id: index as u32 + 1,
            generation,
            width,
            height,
            format,
            pixels: tile,
            source: None,
        });
        ChangedTile {
            index,
            patch,
            transport: PreparedTransport::compress(&image),
            image,
        }
    }
}

impl ChangedTile {
    fn cost(&self) -> usize {
        self.image.pixels.len()
            + self
                .transport
                .as_ref()
                .map_or(0, PreparedTransport::byte_len)
    }
}

#[derive(Default)]
struct SubmittedDelta {
    generation: Option<u64>,
    images: Vec<Arc<Image>>,
    layout: Option<Vec<Placement>>,
    tiles: Vec<(usize, Placement)>,
}

impl SubmittedDelta {
    fn patch(&mut self, index: usize, placement: Placement, image: Arc<Image>) {
        if self
            .generation
            .is_some_and(|generation| image.generation <= generation)
        {
            self.images.push(image);
            if self.layout.is_none() {
                self.tiles.push((index, placement));
            }
        }
    }

    fn replace_layout(&mut self, mut layout: Vec<Placement>) {
        if self.layout.is_none() {
            for (index, placement) in self.tiles.drain(..) {
                layout[index] = placement;
            }
            self.layout = Some(layout);
        }
    }
}

/// A borrowed live pixel view mounted in a scene.
#[derive(Clone, Copy)]
pub struct Live<'a>(pub(crate) &'a View);

impl std::fmt::Debug for Live<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fit.fmt(f)
    }
}

impl PartialEq for Live<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Live<'_> {}

/// Retained scene for a fitted live pixel surface. Mount as an ordinary
/// [`crate::Surface`] so scene clipping and the physical writer handle overlays.
pub struct View {
    fit: Fit,
    tile_count: usize,
    frame: Frame,
    ready: bool,
    generation: u64,
    adaptive: bool,
    submitted: RefCell<SubmittedDelta>,
    pressure: Cell<Option<crate::render::PixelBudget>>,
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
            ready: false,
            generation: 0,
            adaptive: false,
            submitted: RefCell::default(),
            pressure: Cell::new(None),
        }
    }

    /// Geometry of the retained image, before other scene surfaces occlude it.
    pub fn fit(&self) -> Fit {
        self.fit
    }

    /// Pre-occlusion image and placement estimate for this view's retained tiles.
    pub fn retained_budget(&self) -> (usize, usize) {
        let (columns, rows) = self.fit.tile_grid();
        let stock = usize::try_from(u64::from(columns).saturating_mul(u64::from(rows)))
            .unwrap_or(usize::MAX);
        (
            self.frame.images.len().max(stock),
            self.frame.placements.len().max(stock),
        )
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
        if !self.ready
            || body.width == 0
            || body.height == 0
            || body.size(screen) != self.fit.viewport
        {
            return None;
        }
        Some(self.live_surface(id, body, &self.frame, host.background, host.foreground))
    }

    /// Present this fixed-tile view's sole mount in a scrolled frame. `body` must
    /// be the visible intersection, with the mount translated into its local cells.
    /// Adaptive views require their full viewport for previous-frame admission.
    pub fn mounted_surface<'a>(
        &'a self,
        id: &'a str,
        body: Rect,
        frame: &'a Frame,
        paper: Option<[u8; 3]>,
        ink: Option<[u8; 3]>,
    ) -> Option<Surface<'a>> {
        (self.ready && !self.adaptive && !frame.placements.is_empty())
            .then(|| self.live_surface(id, body, frame, paper, ink))
    }

    fn live_surface<'a>(
        &'a self,
        id: &'a str,
        body: Rect,
        frame: &'a Frame,
        background: Option<[u8; 3]>,
        foreground: Option<[u8; 3]>,
    ) -> Surface<'a> {
        Surface {
            id,
            rect: body,
            frame,
            palette: Some(PaletteOverride {
                background,
                foreground,
                palette: &[],
                preserve_ansi: 0,
            }),
            content: SurfaceContent::LivePixels(Live(self)),
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
        }
    }

    /// Add the retained tiles to a larger graphics frame at a possibly negative cell
    /// origin, for a view that scrolls inside other content. The compositor clips them.
    /// Reports whether a complete baseline was available.
    pub fn mount(&self, frame: &mut Frame, origin: (i32, i32)) -> bool {
        if !self.ready {
            return false;
        }
        frame
            .images
            .extend(self.frame.images.iter().map(Arc::clone));
        frame
            .placements
            .extend(self.frame.placements.iter().map(|placement| Placement {
                col: placement.col + origin.0,
                row: placement.row + origin.1,
                ..placement.clone()
            }));
        true
    }

    /// Resolve a cell center against the submitted scene containing this view.
    /// Rejects letterboxing and cells covered by another surface. The caller
    /// still owns overlay capture and source/attachment generation checks.
    pub fn source_at(&self, id: &str, hits: &HitMap, col: u16, row: u16) -> Option<(u32, u32)> {
        let (cover, rect) = hits.cell_cover(col, row)?;
        if cover != id
            || !self.ready
            || (rect.width, rect.height) != (self.fit.viewport.cols, self.fit.viewport.rows)
        {
            return None;
        }
        self.fit.source_cell(col - rect.x, row - rect.y)
    }

    /// Apply a worker update to its matching fit after the baseline, in strictly
    /// increasing generation order, including replacements at the same fit.
    /// Append the newly registered transports to `transports`.
    ///
    /// Panics if a tiled update skips an uninitialized slot.
    pub fn apply(&mut self, update: PixelUpdate, transports: &mut Vec<PreparedTransport>) {
        let PixelUpdate {
            tiles,
            layout,
            generation,
        } = update;
        self.generation = generation;
        let submitted = self.submitted.get_mut();
        if let Some(layout) = layout {
            self.frame.images.retain(|image| {
                layout
                    .images
                    .binary_search(&(image.id, image.generation))
                    .is_ok()
                    || {
                        if submitted
                            .generation
                            .is_some_and(|generation| image.generation <= generation)
                        {
                            submitted.images.push(Arc::clone(image));
                        }
                        false
                    }
            });
            for tile in tiles {
                self.frame.images.push(tile.image);
                transports.extend(tile.transport);
            }
            if layout.tiled {
                self.frame.images.sort_unstable_by_key(|image| image.id);
            }
            let old = std::mem::replace(&mut self.frame.placements, layout.placements);
            if submitted.generation.is_some() {
                submitted.replace_layout(old);
            }
            self.adaptive = !layout.tiled;
            self.ready = true;
            return;
        }
        for tile in tiles {
            let patch = tile.patch;
            let placement =
                self.fit
                    .place(tile.image.key(), tile.image.id, patch, (patch.x, patch.y));
            if tile.index == self.frame.images.len() {
                self.frame.images.push(tile.image);
                self.frame.placements.push(placement);
            } else {
                let old = std::mem::replace(&mut self.frame.images[tile.index], tile.image);
                let previous = std::mem::replace(&mut self.frame.placements[tile.index], placement);
                submitted.patch(tile.index, previous, old);
            }
            transports.extend(tile.transport);
        }
        self.ready = self.frame.images.len() == self.tile_count;
    }

    pub(crate) fn adaptive(&self) -> bool {
        self.adaptive
    }

    pub(crate) fn previous(&self) -> Option<Frame> {
        let submitted = self.submitted.borrow();
        if submitted.generation? == self.generation {
            return None;
        }
        let mut frame = graphics_frame(self.fit.viewport);
        frame.placements = submitted.layout.clone().unwrap_or_else(|| {
            let mut placements = self.frame.placements.clone();
            for &(index, ref placement) in &submitted.tiles {
                placements[index] = placement.clone();
            }
            placements
        });
        let mut images: HashMap<_, _> = self
            .frame
            .images
            .iter()
            .chain(&submitted.images)
            .map(|image| (image.key(), image))
            .collect();
        frame
            .images
            .extend(frame.placements.iter().filter_map(|placement| {
                images
                    .remove(&ImageKey {
                        id: placement.image_id,
                        generation: placement.generation,
                    })
                    .map(Arc::clone)
            }));
        Some(frame)
    }

    pub(crate) fn submitted_current(&self) {
        let mut submitted = self.submitted.borrow_mut();
        submitted.generation = Some(self.generation);
        submitted.images.clear();
        submitted.layout = None;
        submitted.tiles.clear();
    }

    pub(crate) fn pressure(&self) -> Option<crate::render::PixelBudget> {
        self.pressure.get()
    }

    pub(crate) fn set_pressure(&self, pressure: Option<crate::render::PixelBudget>) {
        self.pressure.set(pressure);
    }

    /// Whether this view needs a stock tiled replacement for its current fit.
    pub fn needs_fixed_tiles(&self) -> bool {
        self.pressure().is_some()
    }

    /// Ordered publication generation of the current adaptive frame, if any.
    pub fn adaptive_generation(&self) -> Option<u64> {
        self.adaptive.then_some(self.generation)
    }

    /// Share the latest complete adaptive publication for off-path compaction.
    /// Fixed tiles and uninitialized views do not need a crop snapshot.
    pub fn complete_crops(&self) -> Option<Complete> {
        (self.ready && self.adaptive).then(|| Complete {
            fit: self.fit,
            generation: self.generation,
            images: self.frame.images.clone(),
            placements: self.frame.placements.clone(),
        })
    }
}
