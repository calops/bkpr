use super::{ChangedTile, Fit, MAX_RGBA_BYTES, Patch, TILE};
use bkpr_protocol::{ImageKey, Placement};
use std::ops::Range;

const SLICE: u32 = 16;
const NO_SOURCE: usize = usize::MAX;

pub(super) struct Bands {
    slabs: Vec<Slab>,
    published_crops: bool,
}

pub(super) struct Relayout {
    pub(super) placements: Vec<Placement>,
    pub(super) images: Vec<(u32, u64)>,
    pub(super) tiled: bool,
}

impl Bands {
    pub(super) fn new(fit: Fit) -> Option<Self> {
        let (width, height) = fit.extent;
        let (columns, slabs) = fit.tile_grid();
        let cells = u64::from(columns) * u64::from(height.div_ceil(SLICE));
        // Every live image and crop owns at least one of these cells. Keep the
        // current host image width and absolute canonical resource limits.
        if fit.source != fit.extent
            || !(TILE + 1..=8192).contains(&width)
            || cells > crate::MAX_IMAGES as u64
            || 2 * u64::from(width) * u64::from(height) * 4 > MAX_RGBA_BYTES
        {
            return None;
        }
        Some(Self {
            slabs: (0..slabs)
                .map(|row| Slab::new(width, row * TILE, height))
                .collect(),
            published_crops: false,
        })
    }

    pub(super) fn slab(&mut self, row: usize) -> &mut Slab {
        &mut self.slabs[row]
    }

    pub(super) fn live_bytes(&self) -> usize {
        self.slabs.iter().map(Slab::live_bytes).sum()
    }

    pub(super) fn layout(&mut self, fit: Fit, changed: bool, force: bool) -> Option<Relayout> {
        if !changed {
            return None;
        }
        let cropped = self.slabs.iter().any(Slab::has_band);
        if !std::mem::replace(&mut self.published_crops, cropped) && !cropped && !force {
            return None;
        }
        let mut layout = Relayout {
            placements: Vec::new(),
            images: Vec::new(),
            tiled: !cropped,
        };
        for slab in &mut self.slabs {
            slab.project(fit, &mut layout.placements);
            layout.images.extend(
                slab.sources
                    .iter()
                    .flatten()
                    .map(|source| (source.key.id, source.key.generation)),
            );
        }
        layout.images.sort_unstable();
        Some(layout)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Upload {
    Tiles,
    Band(Range<u32>),
    Rebuild,
}

pub(super) struct Slab {
    width: u32,
    top: u32,
    height: u32,
    columns: usize,
    bytes: usize,
    owner: Vec<usize>,
    sources: Vec<Option<Resident>>,
    keep: Vec<bool>,
    projected: Vec<bool>,
    damage: Option<Range<u32>>,
}

struct Resident {
    key: ImageKey,
    patch: Patch,
    cost: usize,
    cells: usize,
}

impl Slab {
    fn new(width: u32, top: u32, extent_height: u32) -> Self {
        let height = TILE.min(extent_height - top);
        let columns = width.div_ceil(TILE) as usize;
        let cells = columns * height.div_ceil(SLICE) as usize;
        Self {
            width,
            top,
            height,
            columns,
            bytes: 0,
            owner: vec![NO_SOURCE; cells],
            sources: Vec::new(),
            keep: Vec::new(),
            projected: vec![false; cells],
            damage: None,
        }
    }

    pub(super) fn damage(&mut self, y: &Range<u32>) {
        let top = y.start.max(self.top) / SLICE * SLICE;
        let bottom = (y.end.div_ceil(SLICE) * SLICE).min(self.top + self.height);
        match &mut self.damage {
            Some(known) => {
                known.start = known.start.min(top);
                known.end = known.end.max(bottom);
            }
            None => self.damage = Some(top..bottom),
        }
    }

    fn has_band(&self) -> bool {
        self.sources
            .iter()
            .flatten()
            .any(|resource| resource.patch.width > TILE)
    }

    fn reservation(pixels: usize, channels: usize) -> usize {
        // `PreparedTransport::compress` keeps only strictly smaller encodings.
        2 * pixels * channels
    }

    fn surviving(&mut self, replaces: impl Fn(usize, u32) -> bool) -> usize {
        self.keep.resize(self.sources.len(), false);
        self.keep.fill(false);
        for (i, &source) in self.owner.iter().enumerate() {
            let y = self.top + (i / self.columns) as u32 * SLICE;
            if source != NO_SOURCE && !replaces(i % self.columns, y) {
                self.keep[source] = true;
            }
        }
        self.sources
            .iter()
            .zip(&self.keep)
            .filter(|&(_, keep)| *keep)
            .map(|(source, _)| source.as_ref().expect("surviving crop source").cost)
            .sum()
    }

    pub(super) fn plan(
        &mut self,
        dirty: &[bool],
        channels: usize,
        ceiling: usize,
        force_tiles: bool,
    ) -> Upload {
        let candidate = self.damage.take();
        if force_tiles || self.sources.is_empty() {
            return Upload::Tiles;
        }
        let mut dirty_pixels = 0;
        let mut dirty_columns = 0;
        for (column, &dirty) in dirty.iter().enumerate() {
            if dirty {
                dirty_columns += 1;
                dirty_pixels += self.height * TILE.min(self.width - column as u32 * TILE);
            }
        }
        if let Some(band) = candidate {
            let area = self.width * (band.end - band.start);
            if dirty_columns > 1 && area < dirty_pixels {
                let surviving = self.surviving(|_, y| band.contains(&y));
                let available = ceiling.saturating_sub(surviving);
                if Self::reservation(area as usize, channels) <= available {
                    return Upload::Band(band);
                }
            }
        }
        let stock_ceiling = Self::reservation((self.width * self.height) as usize, channels);
        if (!self.has_band() && stock_ceiling <= ceiling)
            || self.surviving(|column, _| dirty[column])
                + Self::reservation(dirty_pixels as usize, channels)
                <= ceiling
        {
            Upload::Tiles
        } else {
            Upload::Rebuild
        }
    }

    pub(super) fn live_bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn record(&mut self, tile: &ChangedTile) {
        let patch = tile.patch;
        let left = (patch.x / TILE) as usize;
        let right = (patch.x + patch.width).div_ceil(TILE) as usize;
        let top = ((patch.y - self.top) / SLICE) as usize;
        let bottom = (patch.y + patch.height - self.top).div_ceil(SLICE) as usize;

        for row in top..bottom {
            let offset = row * self.columns;
            for previous in &self.owner[offset + left..offset + right] {
                if *previous == NO_SOURCE {
                    continue;
                }
                let slot = &mut self.sources[*previous];
                let resource = slot.as_mut().expect("live crop source");
                resource.cells -= 1;
                if resource.cells == 0 {
                    self.bytes -= resource.cost;
                    *slot = None;
                }
            }
        }
        let resource = Resident {
            key: tile.image.key(),
            patch,
            cost: tile.cost(),
            cells: (right - left) * (bottom - top),
        };
        self.bytes += resource.cost;
        let source = if let Some(slot) = self.sources.iter().position(Option::is_none) {
            self.sources[slot] = Some(resource);
            slot
        } else {
            self.sources.push(Some(resource));
            self.sources.len() - 1
        };
        for row in top..bottom {
            let offset = row * self.columns;
            self.owner[offset + left..offset + right].fill(source);
        }
    }

    fn project(&mut self, fit: Fit, placements: &mut Vec<Placement>) {
        let rows = self.owner.len() / self.columns;
        self.projected.fill(false);
        for top in 0..rows {
            let start = top * self.columns;
            let mut left = 0;
            while left < self.columns {
                let first = start + left;
                if self.projected[first] {
                    left += 1;
                    continue;
                }
                let source = self.owner[first];
                let free = |cell: usize| !self.projected[cell] && self.owner[cell] == source;
                let right = (left + 1..self.columns)
                    .find(|&col| !free(start + col))
                    .unwrap_or(self.columns);
                let bottom = (top + 1..rows)
                    .find(|row| !(left..right).all(|col| free(row * self.columns + col)))
                    .unwrap_or(rows);
                for row in top..bottom {
                    let offset = row * self.columns;
                    self.projected[offset + left..offset + right].fill(true);
                }
                let x = left as u32 * TILE;
                let y = self.top + top as u32 * SLICE;
                let patch = Patch {
                    x,
                    y,
                    width: (right as u32 * TILE).min(self.width) - x,
                    height: (bottom as u32 * SLICE).min(self.height) - top as u32 * SLICE,
                };
                let resource = self.sources[source].as_ref().expect("live crop source");
                placements.push(fit.place(
                    resource.key,
                    placements.len() as u32 + 1,
                    patch,
                    (resource.patch.x, resource.patch.y),
                ));
                left = right;
            }
        }
    }
}
