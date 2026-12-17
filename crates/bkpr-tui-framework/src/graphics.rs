//! Off-thread SVG and material preparation for scene image resources.
//! Placement appends frame resources; terminal output remains renderer-owned.
use crate::ColorProbe;
use crate::decoration::{self, DecorationGeometry, DecorationStyle, PreparedDecoration};
use crate::joined::{JoinedCache, JoinedSurface, OpaqueSpan, PreparedJoined};
use crate::tree_guides::{Path as GuidePath, TreeGuide};
use crate::{TerminalGuard, prepared_png::PreparedTransport, raster_cache::RasterCache};
use bkpr_protocol::{ColorSource, Frame, Image, ImageLayer, PixelFormat, Placement, Size};
use resvg::{tiny_skia, usvg};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

const MAX_SIDE: u32 = 512;
const MAX_COLORS: usize = 32;
const MAX_IMAGES: usize = 64;
const MAX_ASSETS: usize = 8;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECORATIONS: usize = 28;
const MAX_DECORATION_CACHE: usize = MAX_DECORATIONS;
const MAX_DECORATION_BYTES: usize = 8 * 1024 * 1024;
const MAX_RETAINED_DECORATION_BYTES: usize = 1024 * 1024;

/// Trusted embedded SVG used as an alpha mask for caller-selected colors.
pub struct SvgAsset {
    /// Asset identifier, unique within one preparer.
    pub id: u32,
    /// SVG source, limited to 64 KiB.
    pub svg: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AssetKey {
    Caller(u32),
    Guide(GuideMask),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuideMask {
    Stem,
    Arm,
    Lower,
    Elbow,
}

macro_rules! guide_mask {
    ($path:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 20 20" preserveAspectRatio="none"><path fill="none" stroke="white" stroke-width="2" d=""#,
            $path,
            r#""/></svg>"#,
        )
    };
}
const GUIDE_MASKS: [(GuideMask, &str); 4] = [
    (GuideMask::Stem, guide_mask!("M5 0V20")),
    (GuideMask::Arm, guide_mask!("M5 10H20")),
    (GuideMask::Lower, guide_mask!("M5 7V20")),
    (GuideMask::Elbow, guide_mask!("M5 0V5Q5 10 10 10H20")),
];
const MAX_GUIDE_VARIANTS: usize = 2 * GUIDE_MASKS.len();

#[derive(Clone, Copy, PartialEq, Eq)]
struct Config {
    width: u32,
    height: u32,
    colors: [[u8; 3]; MAX_COLORS],
    len: usize,
    cell: [u32; 2],
    decorations: [Option<DecorationStyle>; MAX_DECORATIONS],
    guide_inks: Option<[[u8; 3]; 2]>,
    joined: Option<JoinedSurface>,
}
impl Config {
    fn new(size: Size, span: [u16; 2]) -> Option<Self> {
        let width = size.cell_width.checked_mul(u32::from(span[0]))?;
        let height = size.cell_height.checked_mul(u32::from(span[1]))?;
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        Some(Self {
            width,
            height,
            colors: [[0; 3]; MAX_COLORS],
            len: 0,
            cell: [size.cell_width, size.cell_height],
            decorations: [None; MAX_DECORATIONS],
            guide_inks: None,
            joined: None,
        })
    }
    fn add(&mut self, rgb: Option<[u8; 3]>) {
        if let Some(rgb) = rgb
            && self.len < MAX_COLORS
            && !self.colors[..self.len].contains(&rgb)
        {
            self.colors[self.len] = rgb;
            self.len += 1;
        }
    }

    fn inks(&self, asset: AssetKey) -> &[[u8; 3]] {
        match asset {
            AssetKey::Caller(_) => &self.colors[..self.len],
            AssetKey::Guide(_) => self.guide_inks.as_ref().map_or(&[], |inks| {
                if inks[0] == inks[1] { &inks[..1] } else { inks }
            }),
        }
    }
}
#[derive(Clone)]
struct Entry {
    asset: AssetKey,
    rgb: [u8; 3],
    image: Arc<Image>,
    png: Option<PreparedTransport>,
}
impl Entry {
    fn bytes(&self) -> usize {
        self.image.pixels.len() + self.png.as_ref().map_or(0, PreparedTransport::byte_len)
    }

    fn matches(&self, asset: AssetKey, config: &Config, rgb: [u8; 3]) -> bool {
        self.asset == asset
            && self.rgb == rgb
            && self.image.width == config.width
            && self.image.height == config.height
    }
}
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PreparationWork {
    decoration_rasters: usize,
    decoration_hits: usize,
    decoration_entries: usize,
    decoration_bytes: usize,
}
struct Publication {
    generation: u64,
    entries: Vec<Entry>,
    decorations: Vec<PreparedDecoration>,
    joined: Option<Arc<PreparedJoined>>,
}

#[derive(Default)]
struct State {
    desired: Option<(u64, Config)>,
    published: Option<Publication>,
    stop: bool,
    #[cfg(test)]
    work: PreparationWork,
}
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    generation: AtomicU64,
}

/// Coalescing image preparer with bounded caches and generation-scoped resources.
///
/// Poll [`Self::wake_fd`], call [`Self::drain`] on readability, and repaint when
/// it returns `true`. Disabling presentation retains worker caches.
pub struct SvgGraphics {
    enabled: bool,
    span: [u16; 2],
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    wake: UnixStream,
    config: Option<Config>,
    core_ready: bool,
    ready: Vec<Entry>,
    decorations: Vec<PreparedDecoration>,
    joined_request: Option<JoinedSurface>,
    joined: Option<Arc<PreparedJoined>>,
    joined_cache: JoinedCache,
    foreground: Option<[u8; 3]>,
    palette: HashMap<usize, [u8; 3]>,
    color_revision: Option<u64>,
    guide_inks: Option<[[u8; 3]; 2]>,
    uploads_dirty: bool,
}
impl SvgGraphics {
    /// Start a worker for one to eight uniquely identified assets and a nonzero
    /// cell span. Reject sources over 64 KiB; SVG parse failures leave that asset
    /// unavailable. Socket or worker creation failures return I/O errors.
    pub fn new(assets: &'static [SvgAsset], columns: u16, rows: u16) -> io::Result<Self> {
        Self::new_with_cache(assets, columns, rows, None)
    }

    /// Start a preparer with an optional shared, bounded persistent raster cache.
    ///
    /// The caller owns the cache path. All filesystem and codec work runs on the
    /// worker; unavailable or corrupt entries regenerate normally. Only reusable
    /// artwork/material patches persist, never pane contents or complete layouts.
    /// Asset validation and creation errors match [`Self::new`].
    pub fn new_with_cache(
        assets: &'static [SvgAsset],
        columns: u16,
        rows: u16,
        cache_root: Option<PathBuf>,
    ) -> io::Result<Self> {
        if assets.is_empty()
            || assets.len() > MAX_ASSETS
            || columns == 0
            || rows == 0
            || assets.iter().any(|asset| asset.svg.len() > 64 * 1024)
            || assets
                .iter()
                .enumerate()
                .any(|(i, a)| assets[..i].iter().any(|b| a.id == b.id))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SVG asset set or cell span",
            ));
        }
        let (wake, notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            generation: AtomicU64::new(0),
        });
        let target = Arc::clone(&shared);
        // Distinguish resources from other preparers or a replacement instance
        // mounted under the same stable Scene surface id.
        static RESOURCE_GENERATION: AtomicU64 = AtomicU64::new(1);
        let resource_generation = RESOURCE_GENERATION.fetch_add(1, Ordering::Relaxed);
        let worker = thread::Builder::new()
            .name("bkpr-svg".into())
            .spawn(move || run(target, notify, assets, resource_generation, cache_root))?;
        Ok(Self {
            enabled: true,
            span: [columns, rows],
            shared,
            worker: Some(worker),
            wake,
            config: None,
            core_ready: false,
            ready: Vec::new(),
            decorations: Vec::new(),
            joined_request: None,
            joined: None,
            joined_cache: JoinedCache::default(),
            foreground: None,
            palette: HashMap::new(),
            color_revision: None,
            guide_inks: None,
            uploads_dirty: false,
        })
    }

    /// Register newly published preencoded PNGs with the existing terminal writer.
    /// This performs no I/O or codec work and does nothing without a new publication.
    pub fn register_uploads(&mut self, terminal: &mut TerminalGuard) {
        if !self.uploads_dirty {
            return;
        }
        terminal.register_prepared_transports(
            self.ready
                .iter()
                .filter_map(|entry| entry.png.as_ref())
                .chain(
                    self.decorations
                        .iter()
                        .filter_map(|entry| entry.png.as_ref()),
                )
                .chain(self.joined.iter().flat_map(|joined| joined.png_uploads())),
        );
        self.uploads_dirty = false;
    }
    /// Borrow the nonblocking publication-notification descriptor for polling.
    pub fn wake_fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// Set presentation eligibility without changing terminal capability evidence.
    /// Disabling revokes prepared placements and pending work but retains caches.
    /// Returns whether eligibility changed; enabling requires another prepare call.
    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        if self.enabled == enabled {
            return false;
        }
        self.enabled = enabled;
        if !enabled {
            self.configure(None);
        }
        true
    }

    /// Return whether presentation is enabled, independently of host support.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Set active and inactive inks for the next preparation of two-cell artwork.
    /// If either ink is not explicit RGB, keep Unicode tree guides.
    pub fn tree_guide_inks(&mut self, inks: [ColorSource; 2]) {
        self.guide_inks = match inks {
            [ColorSource::Rgb(active), ColorSource::Rgb(inactive)] if self.span == [2, 1] => {
                Some([active, inactive])
            }
            _ => None,
        };
    }

    /// Request icons for the measured cell size and actual foreground sources.
    /// Unresolved colors or unsupported graphics leave those icons unavailable.
    pub fn prepare(&mut self, host: &ColorProbe, size: Size, sources: &[ColorSource]) {
        self.prepare_with_decorations(host, size, sources, &[]);
    }

    /// Request icons and a bounded set of distinct caller-supplied materials.
    ///
    /// Exact published resources remain usable while missing variants prepare.
    /// Unresolved colors, unsupported geometry, or exhausted preparation budgets
    /// leave the corresponding resources unavailable.
    pub fn prepare_with_decorations(
        &mut self,
        host: &ColorProbe,
        size: Size,
        sources: &[ColorSource],
        decorations: &[DecorationStyle],
    ) {
        if !self.enabled {
            return;
        }
        if self.color_revision != Some(host.revision) {
            self.foreground = host.foreground;
            self.palette.clone_from(&host.palette);
            self.color_revision = Some(host.revision);
        }
        let mut next = host
            .graphics
            .supported()
            .then(|| Config::new(size, self.span))
            .flatten();
        if let Some(config) = next.as_mut() {
            let mut count = 0;
            config.joined = self.joined_request;
            config.guide_inks = self.guide_inks;
            for style in decorations {
                if config.decorations[..count].contains(&Some(*style)) {
                    continue;
                }
                if count == MAX_DECORATIONS {
                    break;
                }
                config.decorations[count] = Some(*style);
                count += 1;
            }
            config.add(self.foreground);
            for source in sources {
                config.add(self.resolve(*source));
            }
            // Canonicalize order so row movement cannot invalidate raster work.
            config.colors[..config.len].sort_unstable();
            if config.len == 0
                && config.guide_inks.is_none()
                && config.decorations.iter().all(Option::is_none)
                && config.joined.is_none()
            {
                next = None;
            }
        }
        self.configure(next);
    }

    fn configure(&mut self, next: Option<Config>) {
        if next == self.config {
            return;
        }
        let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let published = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .published
            .take();
        if let Some(publication) = published
            && publication.generation == generation - 1
        {
            self.publish(publication);
        }
        let mut previous_materials = self.config;
        let mut next_materials = next;
        if let Some(config) = previous_materials.as_mut() {
            config.joined = None;
        }
        if let Some(config) = next_materials.as_mut() {
            config.joined = None;
        }
        if previous_materials != next_materials {
            // Completion applies to the whole request, but residency belongs to
            // each exact resource. A new color must not withdraw other icons or
            // unchanged contours while the worker prepares the missing variant.
            self.core_ready = false;
        }
        self.ready.retain(|entry| {
            next.is_some_and(|config| {
                config.inks(entry.asset).contains(&entry.rgb)
                    && entry.matches(entry.asset, &config, entry.rgb)
            })
        });
        self.decorations.retain(|entry| {
            next.is_some_and(|config| {
                entry.cell == config.cell && config.decorations.contains(&Some(entry.style))
            })
        });
        self.joined = next.and_then(|config| {
            config
                .joined
                .and_then(|request| self.joined_cache.get(request, config.cell))
        });
        let complete = self.core_ready
            && next.is_some_and(|config| config.joined.is_none() || self.joined.is_some());
        self.config = next;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.desired = if complete {
            None
        } else {
            next.map(|config| (generation, config))
        };
        state.published = None;
        if state.desired.is_some() {
            self.shared.changed.notify_one();
        }
    }
    fn resolve(&self, source: ColorSource) -> Option<[u8; 3]> {
        match source {
            ColorSource::Default => self.foreground,
            ColorSource::Palette(index) => self.palette.get(&usize::from(index)).copied(),
            ColorSource::Rgb(rgb) => Some(rgb),
        }
    }
    /// Drain notifications and adopt the latest matching publication.
    /// Returns whether a publication was adopted, or an error if the wake socket failed.
    pub fn drain(&mut self) -> io::Result<bool> {
        let mut bytes = [0; 128];
        loop {
            match self.wake.read(&mut bytes) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "chrome worker closed",
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let published = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .published
            .take();
        if let Some(publication) = published
            && publication.generation == self.shared.generation.load(Ordering::Acquire)
        {
            self.publish(publication);
            return Ok(true);
        }
        Ok(false)
    }

    fn publish(&mut self, publication: Publication) {
        self.uploads_dirty = true;
        self.ready = publication.entries;
        self.decorations = publication.decorations;
        self.core_ready = true;
        if let Some(prepared) = &publication.joined {
            self.joined_cache.remember(prepared);
        }
        self.joined = publication.joined;
    }

    /// Identity of a ready material for retained presentations, when enabled.
    pub fn decoration_key(&self, style: DecorationStyle) -> Option<bkpr_protocol::ImageKey> {
        self.enabled
            .then(|| self.decorations.iter().find(|entry| entry.style == style))
            .flatten()
            .map(|entry| entry.image.key())
    }

    /// Retain matching-cell material sources without adding placements.
    /// Inactive variants are admitted while total frame image bytes stay within
    /// 1 MiB and total frame images stay at most `max_images`; the renderer
    /// uploads them only when placed.
    pub fn retain_decoration_sources(
        &self,
        frame: &mut Frame,
        styles: &[DecorationStyle],
        max_images: usize,
    ) {
        let Some(config) = &self.config else {
            return;
        };
        if config.cell != [frame.size.cell_width, frame.size.cell_height] {
            return;
        }
        let mut bytes: usize = frame.images.iter().map(|image| image.pixels.len()).sum();
        for style in styles {
            if frame.images.len() >= max_images {
                break;
            }
            let Some(material) = self
                .decorations
                .iter()
                .find(|material| material.style == *style)
            else {
                continue;
            };
            if !frame
                .images
                .iter()
                .any(|image| image.key() == material.image.key())
                && bytes.saturating_add(material.image.pixels.len())
                    <= MAX_RETAINED_DECORATION_BYTES
            {
                bytes += material.image.pixels.len();
                frame.images.push(Arc::clone(&material.image));
            }
        }
    }

    /// Append a prepared perimeter, reserving 64 placement IDs from `base`.
    /// Returns `false` without changing the frame when unavailable or unsupported.
    pub fn decorate_window(
        &self,
        frame: &mut Frame,
        rect: crate::Rect,
        style: DecorationStyle,
        base: u32,
    ) -> bool {
        self.decorations
            .iter()
            .find(|entry| entry.style == style)
            .is_some_and(|entry| entry.place(frame, rect, base))
    }

    /// Append a perimeter excluding caller-supplied cell rectangles.
    /// Reserve 64 placement IDs from `base`; failure leaves the frame unchanged.
    pub fn decorate_window_clipped(
        &self,
        frame: &mut Frame,
        rect: crate::Rect,
        style: DecorationStyle,
        base: u32,
        exclusions: &[crate::Rect],
    ) -> bool {
        self.decorations
            .iter()
            .find(|entry| entry.style == style)
            .is_some_and(|entry| entry.place_clipped(frame, rect, base, exclusions))
    }

    /// Append a perimeter using absolute pixel bounds and an ownership clip.
    /// Exclusions use frame cell coordinates. Reserve 64 placement IDs from
    /// `base`; failure leaves the frame and native cell geometry unchanged.
    pub fn decorate_window_with_geometry(
        &self,
        frame: &mut Frame,
        rect: crate::Rect,
        style: DecorationStyle,
        base: u32,
        exclusions: &[crate::Rect],
        geometry: DecorationGeometry,
    ) -> bool {
        self.decorations
            .iter()
            .find(|entry| entry.style == style)
            .is_some_and(|entry| entry.place_with_geometry(frame, rect, base, exclusions, geometry))
    }

    /// Set the requested rounded union; `None` withdraws its placements.
    /// Preparation starts once a supported icon/material configuration exists.
    /// Changing only this request preserves matching icon/material readiness.
    pub fn prepare_joined(&mut self, request: Option<JoinedSurface>) {
        self.joined_request = request;
        if !self.enabled {
            return;
        }
        let Some(mut config) = self.config else {
            return;
        };
        config.joined = request;
        self.configure(Some(config));
    }

    /// Return whether the requested rounded union has a prepared layout.
    pub fn joined_ready(&self) -> bool {
        self.joined.is_some()
    }

    /// Return full-cell coverage for the prepared union, or an empty slice.
    /// Spans use request coordinates and are not clipped to the destination frame.
    pub fn joined_opaque_spans(&self) -> &[OpaqueSpan] {
        self.joined
            .as_ref()
            .map_or(&[], |joined| joined.spans.as_slice())
    }

    /// Append union images and placements without changing glyphs or the cursor.
    /// Exclusions suppress only the above-text body, not its shadow or underlay.
    /// Reserve 8192 placement IDs from `base`; failure leaves the frame unchanged.
    pub fn decorate_joined(
        &self,
        frame: &mut Frame,
        base: u32,
        exclusions: &[crate::Rect],
    ) -> bool {
        self.joined
            .as_ref()
            .is_some_and(|joined| joined.place(frame, base, exclusions))
    }

    /// Append an icon above text without changing cells or the cursor.
    ///
    /// `position` is in local surface cells; `offset` is a physical-pixel offset
    /// within that cell. Use a stable scene surface ID and a unique placement ID.
    /// Unavailable resources or mismatched cell geometry leave the frame unchanged.
    pub fn place(
        &self,
        frame: &mut Frame,
        asset_id: u32,
        position: [i32; 2],
        offset: [u32; 2],
        source: ColorSource,
        placement_id: u32,
    ) -> bool {
        self.place_asset(
            frame,
            AssetKey::Caller(asset_id),
            position,
            offset,
            source,
            placement_id,
        )
    }

    fn place_asset(
        &self,
        frame: &mut Frame,
        asset: AssetKey,
        position: [i32; 2],
        offset: [u32; 2],
        source: ColorSource,
        placement_id: u32,
    ) -> bool {
        let [col, row] = position;
        let [offset_x, offset_y] = offset;
        let Some(config) = self.config.as_ref() else {
            return false;
        };
        if frame.size.cell_width.checked_mul(u32::from(self.span[0])) != Some(config.width)
            || frame.size.cell_height.checked_mul(u32::from(self.span[1])) != Some(config.height)
            || offset_x >= frame.size.cell_width
            || offset_y >= frame.size.cell_height
        {
            return false;
        }
        let Some(rgb) = self.resolve(source) else {
            return false;
        };
        let Some(entry) = self
            .ready
            .iter()
            .find(|entry| entry.matches(asset, config, rgb))
        else {
            return false;
        };
        if !frame
            .images
            .iter()
            .any(|image| image.key() == entry.image.key())
        {
            frame.images.push(Arc::clone(&entry.image));
        }
        frame.placements.push(Placement {
            image_id: entry.image.id,
            generation: entry.image.generation,
            placement_id,
            col,
            row,
            offset_x,
            offset_y,
            width: config.width,
            height: config.height,
            source_x: 0,
            source_y: 0,
            source_width: config.width,
            source_height: config.height,
            layer: ImageLayer::AboveText,
            z: 0,
        });
        true
    }

    pub(crate) fn place_tree_guide(
        &self,
        frame: &mut Frame,
        position: [i32; 2],
        guide: TreeGuide,
        path: GuidePath,
        placement: u32,
    ) -> bool {
        let Some([bright, muted]) = self.config.and_then(|config| config.guide_inks) else {
            return false;
        };
        let ink = if path == GuidePath::Muted {
            muted
        } else {
            bright
        };
        let (first, second) = match guide {
            TreeGuide::Stem => ((GuideMask::Stem, ink), None),
            TreeGuide::Tee if path == GuidePath::Turn => {
                ((GuideMask::Lower, muted), Some((GuideMask::Elbow, bright)))
            }
            TreeGuide::Tee => {
                // The arm overlaps the stem at the join. Keep the through path on top.
                let arm = if path == GuidePath::Fork {
                    bright
                } else {
                    muted
                };
                ((GuideMask::Arm, arm), Some((GuideMask::Stem, ink)))
            }
            TreeGuide::Elbow => ((GuideMask::Elbow, ink), None),
        };
        let start = frame.placements.len();
        for (index, (mask, rgb)) in std::iter::once(first).chain(second).enumerate() {
            if !self.place_asset(
                frame,
                AssetKey::Guide(mask),
                position,
                [0, 0],
                ColorSource::Rgb(rgb),
                placement + index as u32,
            ) {
                frame.placements.truncate(start);
                return false;
            }
            let placed = frame.placements.last_mut().unwrap();
            if matches!(mask, GuideMask::Stem | GuideMask::Lower) {
                placed.source_width = frame.size.cell_width;
                placed.width = frame.size.cell_width;
            }
            placed.z = index as i32;
        }
        true
    }
}
impl Drop for SvgGraphics {
    fn drop(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.stop = true;
            state.desired = None;
            state.published = None;
        }
        self.shared.changed.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn current(shared: &Shared, generation: u64) -> bool {
    shared.generation.load(Ordering::Acquire) == generation
}
fn mask(tree: &usvg::Tree, config: &Config) -> Option<Vec<u8>> {
    mask_scaled(tree, config, false)
}

fn mask_scaled(tree: &usvg::Tree, config: &Config, stretch: bool) -> Option<Vec<u8>> {
    let mut pixmap = tiny_skia::Pixmap::new(config.width, config.height)?;
    let size = tree.size();
    let sx = config.width as f32 / size.width();
    let sy = config.height as f32 / size.height();
    let [sx, sy] = if stretch { [sx, sy] } else { [sx.min(sy); 2] };
    let transform = tiny_skia::Transform::from_row(
        sx,
        0.0,
        0.0,
        sy,
        (config.width as f32 - size.width() * sx) / 2.0,
        (config.height as f32 - size.height() * sy) / 2.0,
    );
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Some(
        pixmap
            .data()
            .chunks_exact(4)
            .map(|pixel| pixel[3])
            .collect(),
    )
}

struct Masks {
    size: [u32; 2],
    alpha: Vec<Option<Vec<u8>>>,
}

fn run(
    shared: Arc<Shared>,
    mut notify: UnixStream,
    assets: &'static [SvgAsset],
    resource_generation: u64,
    cache_root: Option<PathBuf>,
) {
    let asset_count = assets.len() + GUIDE_MASKS.len();
    let mut trees: Vec<Option<Option<usvg::Tree>>> = (0..asset_count).map(|_| None).collect();
    let mut cache: VecDeque<Entry> = VecDeque::new();
    let mut cache_bytes = 0;
    let mut next_id = 1u32;
    let mut masks: Option<Masks> = None;
    let mut decoration_cache: VecDeque<PreparedDecoration> = VecDeque::new();
    let mut decoration_bytes = 0;
    let mut persistent = RasterCache::new(cache_root.clone());
    let mut joined_cache = JoinedCache::with_cache(cache_root);
    loop {
        let (generation, config) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while !state.stop && state.desired.is_none() {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if state.stop {
                return;
            }
            state.desired.take().unwrap()
        };
        if !current(&shared, generation) {
            continue;
        }
        let guides = GUIDE_MASKS
            .iter()
            .enumerate()
            .flat_map(|(offset, &(mask, svg))| {
                let asset = AssetKey::Guide(mask);
                config
                    .inks(asset)
                    .iter()
                    .map(move |&rgb| (assets.len() + offset, asset, svg, rgb))
            });
        let markers = config.colors[..config.len].iter().flat_map(|&rgb| {
            assets
                .iter()
                .enumerate()
                .map(move |(index, asset)| (index, AssetKey::Caller(asset.id), asset.svg, rgb))
        });
        let limit = MAX_IMAGES + MAX_GUIDE_VARIANTS;
        let mut entries = Vec::with_capacity(
            (config.len * assets.len()).min(MAX_IMAGES)
                + MAX_GUIDE_VARIANTS * usize::from(config.guide_inks.is_some()),
        );
        let mut bytes = 0;
        let image_bytes = config.width as usize * config.height as usize * 4;
        let mut marker_count = 0;
        for (index, asset, svg, rgb) in guides.chain(markers) {
            if !current(&shared, generation) || bytes + image_bytes > MAX_BYTES {
                break;
            }
            let marker = matches!(asset, AssetKey::Caller(_));
            if marker && marker_count == MAX_IMAGES {
                break;
            }
            let entry = if let Some(index) =
                cache.iter().position(|e| e.matches(asset, &config, rgb))
            {
                if bytes + cache[index].bytes() > MAX_BYTES {
                    continue;
                }
                let entry = cache.remove(index).unwrap();
                cache.push_back(entry.clone());
                entry
            } else {
                // A geometry revisit satisfied by tinted pixels needs no
                // mask allocation or rasterization. Prepare just this
                // asset's mask lazily on the first actual pixel-cache miss.
                if masks
                    .as_ref()
                    .is_none_or(|masks| masks.size != [config.width, config.height])
                {
                    masks = Some(Masks {
                        size: [config.width, config.height],
                        alpha: (0..asset_count).map(|_| None).collect(),
                    });
                }
                let prepared = &mut masks.as_mut().unwrap().alpha[index];
                if prepared.is_none() {
                    *prepared = persistent
                        .prepare(
                            &(
                                match asset {
                                    AssetKey::Guide(_) => "tree-guide",
                                    AssetKey::Caller(_) => "svg-mask",
                                },
                                svg,
                            ),
                            [config.width, config.height],
                            PixelFormat::Gray,
                            || {
                                trees[index]
                                    .get_or_insert_with(|| {
                                        usvg::Tree::from_str(svg, &usvg::Options::default()).ok()
                                    })
                                    .as_ref()
                                    .and_then(|tree| match asset {
                                        AssetKey::Guide(_) => mask_scaled(tree, &config, true),
                                        AssetKey::Caller(_) => mask(tree, &config),
                                    })
                            },
                        )
                        .map(|raster| raster.pixels);
                }
                let Some(alpha) = prepared.as_ref() else {
                    continue;
                };
                let mut pixels = Vec::with_capacity(image_bytes);
                for row in alpha.chunks(config.width as usize) {
                    if !current(&shared, generation) {
                        break;
                    }
                    for a in row {
                        pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], *a]);
                    }
                }
                if pixels.len() != image_bytes {
                    break;
                }
                let Some(following) = next_id.checked_add(1) else {
                    return;
                };
                let png = crate::prepared_png::encode(
                    config.width,
                    config.height,
                    PixelFormat::Rgba,
                    &pixels,
                );
                let image = Arc::new(Image {
                    id: next_id,
                    generation: resource_generation,
                    width: config.width,
                    height: config.height,
                    format: PixelFormat::Rgba,
                    pixels,
                    source: None,
                });
                let entry = Entry {
                    asset,
                    rgb,
                    png: png.map(|png| PreparedTransport::from_verified_png(&image, png)),
                    image,
                };
                let retained_bytes = entry.bytes();
                if bytes + retained_bytes > MAX_BYTES {
                    continue;
                }
                next_id = following;
                while cache.len() >= limit || cache_bytes + retained_bytes > MAX_BYTES {
                    let Some(old) = cache.pop_front() else { break };
                    cache_bytes -= old.bytes();
                }
                cache_bytes += retained_bytes;
                cache.push_back(entry.clone());
                entry
            };
            bytes += entry.bytes();
            marker_count += usize::from(marker);
            entries.push(entry);
        }
        let mut decorations = Vec::new();
        let mut published_bytes = 0;
        for style in config.decorations.into_iter().flatten() {
            if !current(&shared, generation) {
                break;
            }
            let Some([width, height]) = decoration::atlas_size(style, config.cell) else {
                continue;
            };
            let Some(image_bytes) = (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
            else {
                continue;
            };
            if image_bytes > MAX_DECORATION_BYTES
                || published_bytes + image_bytes > MAX_DECORATION_BYTES
            {
                continue;
            }
            let entry = if let Some(index) = decoration_cache
                .iter()
                .position(|entry| entry.style == style && entry.cell == config.cell)
            {
                let entry = decoration_cache.remove(index).unwrap();
                decoration_cache.push_back(entry.clone());
                #[cfg(test)]
                {
                    shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .work
                        .decoration_hits += 1;
                }
                entry
            } else {
                let Some(raster) = persistent.prepare(
                    &("decoration", style, config.cell),
                    [width, height],
                    PixelFormat::Rgba,
                    || decoration::rasterize(style, config.cell),
                ) else {
                    continue;
                };
                #[cfg(test)]
                if raster.rendered {
                    shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .work
                        .decoration_rasters += 1;
                }
                if !current(&shared, generation) {
                    break;
                }
                let Some(following) = next_id.checked_add(1) else {
                    return;
                };
                let image = Arc::new(Image {
                    id: next_id,
                    generation: resource_generation,
                    width,
                    height,
                    format: PixelFormat::Rgba,
                    pixels: raster.pixels,
                    source: None,
                });
                let entry = PreparedDecoration {
                    style,
                    cell: config.cell,
                    png: raster
                        .png
                        .map(|png| PreparedTransport::from_verified_png(&image, png)),
                    image,
                };
                next_id = following;
                let retained_bytes = entry.image.pixels.len()
                    + entry.png.as_ref().map_or(0, PreparedTransport::byte_len);
                if retained_bytes <= MAX_DECORATION_BYTES {
                    while decoration_cache.len() >= MAX_DECORATION_CACHE
                        || decoration_bytes + retained_bytes > MAX_DECORATION_BYTES
                    {
                        let Some(old) = decoration_cache.pop_front() else {
                            break;
                        };
                        decoration_bytes -= old.image.pixels.len()
                            + old.png.as_ref().map_or(0, PreparedTransport::byte_len);
                    }
                    decoration_bytes += retained_bytes;
                    decoration_cache.push_back(entry.clone());
                }
                entry
            };
            published_bytes += image_bytes;
            decorations.push(entry);
        }
        let joined = config.joined.and_then(|request| {
            if !current(&shared, generation) {
                return None;
            }
            joined_cache.prepare(request, config.cell, resource_generation, &mut next_id)
        });
        #[cfg(test)]
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.work.decoration_entries = decoration_cache.len();
            state.work.decoration_bytes = decoration_bytes;
        }
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            return;
        }
        if !current(&shared, generation) {
            continue;
        }
        state.published = Some(Publication {
            generation,
            entries,
            decorations,
            joined,
        });
        drop(state);
        loop {
            match notify.write(&[1]) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static ASSETS: &[SvgAsset] = &[SvgAsset {
        id: 7,
        svg: r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><circle cx="8" cy="8" r="7"/></svg>"#,
    }];
    fn size(width: u32) -> Size {
        Size {
            cols: 8,
            rows: 2,
            cell_width: width,
            cell_height: 20,
        }
    }
    fn host() -> ColorProbe {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.feed(b"10;rgb:ffff/0000/0000");
        host
    }
    fn prepared(graphics: &mut SvgGraphics) {
        let mut poll = libc::pollfd {
            fd: graphics.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(graphics.drain().unwrap());
    }

    #[test]
    fn metric_popup_preserves_content_and_geometry_across_fancy_plain_and_idle() {
        use crate::{Role, Theme, metric_card, popup};
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let size = Size {
            cols: 32,
            rows: 8,
            ..size(10)
        };
        let theme = Theme::default();
        let popup = popup::Layout::bottom(
            crate::Rect {
                x: 1,
                y: 1,
                width: 30,
                height: 7,
            },
            30,
            7,
            2,
        )
        .unwrap();
        let layout = metric_card::Layout::new(popup, 2, metric_card::Viewport::default());
        let rows = [
            metric_card::Row::Text {
                deemphasized: false,
                icon: None,
                label: "Provider bucket",
                value: "25% left",
                badge: None,
                role: Role::Success,
            },
            metric_card::Row::Gauge {
                deemphasized: false,
                fraction: 0.75,
                label: "↻ 15m",
                role: Role::Warning,
                label_role: Role::Base,
            },
        ];
        let material = DecorationStyle {
            kind: decoration::DecorationKind::RaisedSurface,
            ..material()
        };
        let mut card = popup::Popup::new(size);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(material)),
            layout,
            1,
            rows,
        );
        assert!(card.effects().placements.is_empty());
        let plain = card.frame().clone();
        graphics.prepare_with_decorations(&host(), size, &[], &[material]);
        prepared(&mut graphics);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(material)),
            layout,
            1,
            rows,
        );
        assert!(!card.effects().placements.is_empty());
        let body = popup.local().interior();
        for y in body.y..body.y + body.height {
            for x in body.x..body.x + body.width {
                let plain = &plain.rows[usize::from(y)].cells[usize::from(x)];
                let rich = &card.frame().rows[usize::from(y)].cells[usize::from(x)];
                assert_eq!(plain.text, rich.text);
                assert_eq!(plain.width, rich.width);
            }
        }
        let content: String = card.frame().rows[usize::from(popup.local().body().y)]
            .cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(content.contains("25% left"));
        assert!(
            card.frame().rows[usize::from(popup.local().body().y + 1)]
                .cells
                .iter()
                .any(|cell| cell.text == "━")
        );
        let rich = card.frame().clone();
        let image = std::sync::Arc::clone(&card.effects().images[0]);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(material)),
            layout,
            1,
            rows,
        );
        assert_eq!(card.frame(), &rich);
        assert!(std::sync::Arc::ptr_eq(&image, &card.effects().images[0]));
        let effects = card.effects().clone();
        let mut changed = rows;
        if let metric_card::Row::Text { value, .. } = &mut changed[0] {
            *value = "40% left";
        }
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(material)),
            layout,
            2,
            changed,
        );
        assert_eq!(card.effects(), &effects);
        assert!(
            card.frame()
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains("40% left")
        );
        graphics.set_enabled(false);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(material)),
            layout,
            1,
            rows,
        );
        assert_eq!(card.frame(), &plain);
        assert!(card.effects().placements.is_empty());
        graphics.set_enabled(true);
        let recolored = DecorationStyle {
            surface: [70, 90, 110],
            ..material
        };
        graphics.prepare_with_decorations(&host(), size, &[], &[recolored]);
        prepared(&mut graphics);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, size, Some(recolored)),
            layout,
            1,
            rows,
        );
        assert!(!card.effects().placements.is_empty());
        assert_ne!(card.effects().images[0].key(), image.key());
        let resized = Size {
            cell_width: 12,
            cell_height: 24,
            ..size
        };
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, resized, Some(recolored)),
            layout,
            1,
            rows,
        );
        assert!(card.effects().placements.is_empty());
        graphics.prepare_with_decorations(&host(), resized, &[], &[recolored]);
        prepared(&mut graphics);
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, resized, Some(recolored)),
            layout,
            1,
            rows,
        );
        assert!(!card.effects().placements.is_empty());
        assert_eq!(card.effects().size.cell_width, 12);
        let narrower = popup::Layout::new(crate::Rect {
            x: 0,
            y: 0,
            width: 24,
            height: 4,
        })
        .unwrap();
        card.metrics(
            &popup::RenderContext::new(&theme, &graphics, resized, Some(recolored)),
            metric_card::Layout::new(narrower, 2, metric_card::Viewport::default()),
            1,
            rows,
        );
        assert_eq!(card.effects().size.cols, 24);
        for placement in &card.effects().placements {
            assert!(
                u32::try_from(placement.col).unwrap() * 12 + placement.offset_x + placement.width
                    <= 24 * 12
            );
        }
    }

    #[test]
    fn prepared_card_preserves_seams_and_caption_geometry_or_falls_back_whole() {
        use crate::theme::{Role, Theme, ThemeStyles};
        use crate::tile::{
            Action, Actions, Card, Dimensions, Interaction, Layout, Materials, PLACEMENT_IDS,
            RenderContext,
        };
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let size = Size {
            cols: 32,
            rows: 6,
            ..size(10)
        };
        let fg = [130; 3];
        let bg = [20; 3];
        let backdrop = ColorSource::Rgb(bg);
        let fill = Materials::from_palette(fg, bg, size.cell_width, size.cell_height);
        let fill_rgb = [35; 3];
        let mut theme = Theme::default();
        theme.update(&ColorProbe::default(), 0, |_| ThemeStyles {
            base: std::array::from_fn(|_| bkpr_protocol::Style {
                foreground: fg,
                foreground_source: ColorSource::Rgb(fg),
                ..crate::default_style()
            }),
            selected: std::array::from_fn(|_| crate::default_style()),
            panel: std::array::from_fn(|_| crate::default_style()),
        });
        let ink = theme.style(Role::Accent);
        let enabled_faces = crate::button::Materials::new(ink.foreground, 5, 1200, 400, 400);
        let buttons = enabled_faces.with_disabled([70; 3]);
        let [idle, hover, pressed] = *buttons.styles();

        let icon = "\u{f01da}";
        let actions = Actions::new(
            Action {
                name: "Download",
                icon,
                enabled: true,
            },
            Some(Action {
                name: "Open",
                icon: "\u{f03cc}",
                enabled: false,
            }),
        );
        let layout_at = |row| {
            Layout::new(
                Dimensions::card(actions.width(), true),
                (2, row),
                crate::Rect {
                    x: 0,
                    y: 0,
                    width: size.cols,
                    height: size.rows,
                },
                actions,
                true,
            )
            .unwrap()
        };
        let layout = layout_at(1);
        let interaction = Interaction {
            focused: Some(0),
            ..Interaction::default()
        };
        let header = layout.text_row(0).unwrap();
        let outer = layout.outer();
        let mut content = crate::blank(size);
        crate::text(&mut content, header.x, header.y, "report.png", false);
        let underlay = [[11; 3], [21; 3], [31; 3]];
        for (row, rgb) in underlay.into_iter().enumerate() {
            let cap = &mut content.rows[usize::from(outer.y) + row].cells[usize::from(outer.x)];
            cap.style.background = rgb;
            cap.style.background_source = ColorSource::Rgb(rgb);
        }
        let card = Card::new(layout, &content);
        let mut plain = content.clone();
        let mut effects = crate::graphics_frame(size);
        RenderContext::new(
            &mut plain,
            &mut effects,
            &theme,
            &graphics,
            backdrop,
            Some(buttons),
            64,
        )
        .paint(&card, interaction);
        assert!(effects.placements.is_empty());
        graphics.prepare_with_decorations(
            &host(),
            size,
            &[],
            &[
                fill.style(),
                idle,
                hover,
                pressed,
                buttons.disabled_style().unwrap(),
            ],
        );
        prepared(&mut graphics);

        let mut fancy = plain.clone();
        RenderContext::new(
            &mut fancy,
            &mut effects,
            &theme,
            &graphics,
            backdrop,
            Some(buttons),
            64,
        )
        .paint(&card, interaction);
        let primary = layout.action(0).unwrap();
        let secondary = layout.text_row(2).unwrap();
        assert!(layout.action(1).is_none());
        let start = usize::from(primary.x + 1);
        let end = usize::from(primary.x + primary.width - 1);
        let plain_caption = &plain.rows[usize::from(primary.y)].cells[start..end];
        let fancy_caption = &fancy.rows[usize::from(primary.y)].cells[start..end];
        assert_eq!(plain_caption[0].text, icon);
        assert!(plain_caption.iter().any(|cell| cell.text == "D"));
        assert!(
            plain_caption
                .iter()
                .zip(fancy_caption)
                .all(|(plain, fancy)| plain.text == fancy.text)
        );
        for frame in [&plain, &fancy] {
            assert_eq!(
                frame.rows[usize::from(header.y)].cells[usize::from(header.x)].text,
                "r",
            );
        }
        let caps = usize::from(outer.x);
        assert_eq!(plain.rows[usize::from(outer.y)].cells[caps].text, " ");
        assert_eq!(fancy.rows[usize::from(outer.y)].cells[caps].text, " ");
        for (row, rgb) in underlay.into_iter().enumerate() {
            let y = usize::from(outer.y) + row;
            assert_eq!(
                fancy.rows[y].cells[caps].style.background_source,
                ColorSource::Rgb(rgb)
            );
            let x = usize::from(header.x);
            assert_eq!(
                plain.rows[y].cells[x].style.background_source,
                ColorSource::Rgb(fill_rgb)
            );
            assert_eq!(
                fancy.rows[y].cells[x].style.background_source,
                ColorSource::Rgb(rgb)
            );
        }
        assert_eq!(plain.cursor, fancy.cursor);
        assert!(effects.placements.iter().any(|placement| placement.z == -2));
        assert!(effects.placements.iter().any(|placement| placement.z == 0));
        for placement in &effects.placements {
            assert_eq!(placement.layer, bkpr_protocol::ImageLayer::BelowText);
            let x = placement.col as u32 * size.cell_width + placement.offset_x;
            let y = placement.row as u32 * size.cell_height + placement.offset_y;
            let bounds = if placement.z == -2 {
                outer
            } else if placement.row == i32::from(primary.y) {
                primary
            } else {
                secondary
            };
            assert!(x >= u32::from(bounds.x) * size.cell_width);
            let seam = if placement.z == -2 { 2 } else { 0 };
            assert!(y >= u32::from(bounds.y) * size.cell_height + seam);
            assert!(x + placement.width <= u32::from(bounds.x + bounds.width) * size.cell_width);
            assert!(
                y + placement.height
                    <= u32::from(bounds.y + bounds.height) * size.cell_height - seam
            );
        }
        assert!(
            effects
                .placements
                .iter()
                .any(|placement| { placement.z == 0 && placement.row == i32::from(secondary.y) })
        );

        let mut rejected = crate::graphics_frame(size);
        RenderContext::new(
            &mut content,
            &mut rejected,
            &theme,
            &graphics,
            backdrop,
            Some(enabled_faces),
            64,
        )
        .paint(&card, interaction);
        assert!(rejected.images.is_empty());
        assert!(rejected.placements.is_empty());
        assert_eq!(content.rows, plain.rows);

        let mut cells = crate::blank(size);
        let clipped = Card::new(layout_at(-1), &cells);
        let second = Card::new(layout_at(3), &cells);
        let mut clipped_effects = crate::graphics_frame(size);
        let base = 64;
        let mut ctx = RenderContext::new(
            &mut cells,
            &mut clipped_effects,
            &theme,
            &graphics,
            backdrop,
            None,
            base,
        );
        ctx.paint(&clipped, Interaction::default());
        ctx.paint(&second, Interaction::default());
        assert!(clipped_effects.placements.iter().any(|placement| {
            placement.row == 0 && placement.offset_y == 0 && placement.z == -2
        }));
        let bottom = u32::from(clipped.layout.outer().height) * size.cell_height - 2;
        let second_base = base + PLACEMENT_IDS;
        for placement in &clipped_effects.placements {
            if placement.row < i32::from(second.layout.outer().y) {
                assert!((base..second_base).contains(&placement.placement_id));
                assert!(placement.row >= 0);
                assert!(
                    placement.row as u32 * size.cell_height + placement.offset_y + placement.height
                        <= bottom
                );
            } else {
                assert!(
                    (second_base..second_base + PLACEMENT_IDS).contains(&placement.placement_id)
                );
            }
        }
        assert!(
            clipped_effects
                .placements
                .iter()
                .any(|placement| placement.placement_id >= second_base)
        );
    }

    #[test]
    fn tree_junctions_route_ink_into_visible_children() {
        use crate::tree_guides::{Focus, FocusEdge, Prefix};
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let size = size(10);
        let bright = [255, 255, 255];
        let muted = [80, 80, 80];
        let prefix = Prefix::node(1, 0, false);
        let bounds = crate::Rect {
            x: 1,
            y: 0,
            width: 2,
            height: 1,
        };
        graphics.tree_guide_inks([ColorSource::Rgb(bright), ColorSource::Rgb(muted)]);
        graphics.prepare(&host(), size, &[]);
        prepared(&mut graphics);
        let edge = |end| {
            Some(FocusEdge {
                depth: 1,
                start: 0,
                end,
            })
        };
        for (edges, center, bottom, right) in [
            ([edge(0), None], muted, muted, bright),
            ([edge(1), None], bright, bright, muted),
            ([edge(0), edge(1)], bright, bright, bright),
        ] {
            let mut artwork = crate::CellArtwork::new(size, "text", "artwork");
            prefix.paint_fancy(&graphics, &mut artwork, bounds, Focus::at(&edges, 0));
            let frame = &artwork.frame;
            let pixel = |x: u32, y: u32| {
                frame.placements.iter().rev().find_map(|placed| {
                    if x >= placed.source_width || y >= placed.source_height {
                        return None;
                    }
                    let image = frame
                        .images
                        .iter()
                        .find(|image| image.id == placed.image_id)
                        .unwrap();
                    let offset = (y * image.width + x) as usize * 4;
                    let pixel = &image.pixels[offset..offset + 4];
                    (pixel[3] > 0).then(|| <[u8; 3]>::try_from(&pixel[..3]).unwrap())
                })
            };
            assert_eq!(pixel(5, 0), Some(bright));
            assert_eq!(pixel(5, 10), Some(center));
            assert_eq!(pixel(5, 19), Some(bottom));
            assert_eq!(pixel(19, 10), Some(right));
        }
    }

    #[test]
    fn a_material_update_reuses_the_full_marker_and_guide_working_set() {
        static MARKERS: &[SvgAsset] = &[
            SvgAsset {
                id: 7,
                svg: ASSETS[0].svg,
            },
            SvgAsset {
                id: u32::MAX,
                svg: ASSETS[0].svg,
            },
        ];
        let mut graphics = SvgGraphics::new(MARKERS, 2, 1).unwrap();
        let host = host();
        let size = size(10);
        let colors = std::array::from_fn::<_, 31, _>(|i| ColorSource::Rgb([0, i as u8, 200]));
        graphics.tree_guide_inks([ColorSource::Rgb([220; 3]), ColorSource::Rgb([80; 3])]);
        graphics.prepare(&host, size, &colors);
        prepared(&mut graphics);
        let keys = |graphics: &SvgGraphics| {
            graphics
                .ready
                .iter()
                .map(|entry| entry.image.key())
                .collect::<Vec<_>>()
        };
        let before = keys(&graphics);
        assert_eq!(before.len(), 72);
        let mut marker = crate::graphics_frame(size);
        assert!(graphics.place(&mut marker, u32::MAX, [0, 0], [0, 0], colors[0], 1));
        graphics.prepare_with_decorations(&host, size, &colors, &[material()]);
        prepared(&mut graphics);
        assert_eq!(keys(&graphics), before);
    }

    fn placed(graphics: &SvgGraphics, width: u32) -> Frame {
        let mut frame = crate::blank(size(width));
        crate::text(&mut frame, 1, 0, "● label", false);
        assert!(graphics.place(
            &mut frame,
            7,
            [0, 0],
            [width / 2, 0],
            ColorSource::Default,
            1
        ));
        frame
    }
    #[test]
    fn resize_and_palette_invalidation_preserve_text_until_matching_pixels_are_ready() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let mut host = host();
        graphics.prepare(&host, size(10), &[]);
        prepared(&mut graphics);
        let first = placed(&graphics, 10);
        assert!(
            first.images[0]
                .pixels
                .chunks_exact(4)
                .any(|p| p[3] > 0 && p[3] < 255)
        );
        assert!(
            first.images[0]
                .pixels
                .chunks_exact(4)
                .all(|p| p[..3] == [255, 0, 0])
        );
        let original = crate::blank(size(11));
        let mut pending = original.clone();
        graphics.prepare(&host, size(11), &[]);
        assert!(!graphics.place(&mut pending, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        assert_eq!(pending, original);
        prepared(&mut graphics);
        assert_eq!(placed(&graphics, 11).images[0].width, 22);
        graphics.prepare(&host, size(10), &[]);
        prepared(&mut graphics);
        let restored = placed(&graphics, 10);
        assert!(Arc::ptr_eq(&first.images[0], &restored.images[0]));
        host.feed(b"10;rgb:0000/ffff/0000");
        graphics.prepare(&host, size(10), &[]);
        let mut pending = crate::blank(size(10));
        assert!(!graphics.place(&mut pending, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        prepared(&mut graphics);
        let recolored = placed(&graphics, 10);
        assert_ne!(first.images[0].key(), recolored.images[0].key());
        assert!(
            recolored.images[0]
                .pixels
                .chunks_exact(4)
                .all(|p| p[..3] == [0, 255, 0])
        );
    }
    #[test]
    fn placement_deduplicates_shared_pixels_without_touching_text_or_cursor() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        graphics.prepare(&host(), size(11), &[]);
        prepared(&mut graphics);
        let mut frame = placed(&graphics, 11);
        let rows = frame.rows.clone();
        let cursor = frame.cursor.clone();
        assert!(graphics.place(&mut frame, 7, [3, 1], [5, 0], ColorSource::Default, 2));
        assert_eq!(frame.images.len(), 1);
        assert_eq!(frame.placements.len(), 2);
        assert_eq!(frame.rows, rows);
        assert_eq!(frame.cursor, cursor);
        assert_eq!(frame.placements[0].offset_x, 5);
    }
    #[test]
    fn coalesced_resize_publishes_only_the_latest_geometry() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        for width in 1..=32 {
            graphics.prepare(&host, size(width), &[]);
        }
        // An earlier generation may have signalled before it was superseded.
        while graphics.ready.is_empty() {
            let mut poll = libc::pollfd {
                fd: graphics.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
            graphics.drain().unwrap();
        }
        let frame = placed(&graphics, 32);
        assert_eq!(frame.images[0].width, 64);
        assert_eq!(frame.images[0].height, 20);
    }
    fn material() -> DecorationStyle {
        DecorationStyle {
            kind: decoration::DecorationKind::Recessed,
            background: [30; 3],
            surface: [20; 3],
            foreground: [200; 3],
            mark: None,
            mark_width_milli: 0,
            mark_frame_px: None,
            transparent_left_gutter: false,
            inset_px: [5, 5],
            outset_px: [0, 0],
            radius_px: 10,
            sigma_milli: 3000,
            offset_milli: [3500, 3500],
            shadow_opacity_milli: 720,
            lip_width_milli: 1200,
            lip_highlight_milli: 240,
            lip_shade_milli: 240,
        }
    }
    #[test]
    fn retention_follows_requested_style_priority() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let size = size(10);
        let first = DecorationStyle {
            surface: [40; 3],
            ..material()
        };
        let second = DecorationStyle {
            surface: [50; 3],
            ..material()
        };
        graphics.prepare_with_decorations(&host, size, &[], &[first, second]);
        prepared(&mut graphics);
        let first_key = graphics.decoration_key(first).unwrap();
        let second_key = graphics.decoration_key(second).unwrap();
        let mut frame = crate::blank(size);
        graphics.retain_decoration_sources(&mut frame, &[second, first], 1);
        assert_eq!(frame.images.len(), 1);
        assert_eq!(frame.images[0].key(), second_key);
        assert_ne!(second_key, first_key);
    }

    #[test]
    fn changed_requests_keep_exact_published_icons_and_contours_until_missing_variants_are_ready() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let size = Size {
            cols: 12,
            rows: 8,
            ..size(10)
        };
        let rect = crate::Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let fixed = ColorSource::Rgb([10, 20, 30]);
        let added = ColorSource::Rgb([40, 50, 60]);
        let style = material();
        let old = DecorationStyle {
            surface: [50; 3],
            ..style
        };
        let new = DecorationStyle {
            surface: [70; 3],
            ..style
        };
        let place = |graphics: &SvgGraphics, frame: &mut Frame, source| {
            graphics.place(frame, 7, [0, 0], [0, 0], source, 1)
        };
        graphics.prepare_with_decorations(&host, size, &[fixed], &[style, old]);
        prepared(&mut graphics);
        let mut first = crate::blank(size);
        assert!(place(&graphics, &mut first, ColorSource::Default));
        assert!(place(&graphics, &mut first, fixed));
        assert!(graphics.decorate_window(&mut first, rect, style, 64));
        assert!(graphics.decorate_window(&mut first, rect, old, 128));

        graphics.prepare_with_decorations(&host, size, &[fixed, added], &[style, new]);
        let mut pending = crate::blank(size);
        assert!(place(&graphics, &mut pending, ColorSource::Default));
        assert!(place(&graphics, &mut pending, fixed));
        assert!(graphics.decorate_window(&mut pending, rect, style, 64));
        for (original, retained) in first.images.iter().zip(&pending.images) {
            assert!(Arc::ptr_eq(original, retained));
        }
        assert!(!place(&graphics, &mut pending, added));
        assert!(!graphics.decorate_window(&mut pending, rect, new, 128));
        assert!(!graphics.decorate_window(&mut pending, rect, old, 128));

        prepared(&mut graphics);
        let mut complete = crate::blank(size);
        assert!(place(&graphics, &mut complete, ColorSource::Default));
        assert!(place(&graphics, &mut complete, fixed));
        assert!(graphics.decorate_window(&mut complete, rect, style, 64));
        for (retained, published) in pending.images.iter().zip(&complete.images) {
            assert!(Arc::ptr_eq(retained, published));
        }
        assert!(place(&graphics, &mut complete, added));
        assert!(
            complete.images[3]
                .pixels
                .chunks_exact(4)
                .all(|pixel| pixel[..3] == [40, 50, 60])
        );
        assert!(graphics.decorate_window(&mut complete, rect, new, 128));
        assert_ne!(first.images[3].key(), complete.images[4].key());
    }

    #[test]
    fn joined_request_adopts_undrained_matching_icons_and_contours_immediately() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let size = Size {
            cols: 60,
            rows: 20,
            cell_width: 4,
            cell_height: 8,
        };
        let style = material();
        graphics.prepare_with_decorations(&host, size, &[], &[style]);
        let mut poll = libc::pollfd {
            fd: graphics.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        graphics.prepare_joined(Some(JoinedSurface {
            rects_px: [[60, 16, 180, 112], [20, 48, 66, 64]],
            style: DecorationStyle {
                kind: decoration::DecorationKind::RaisedSurface,
                inset_px: [0, 0],
                radius_px: 6,
                sigma_milli: 1200,
                offset_milli: [1400; 2],
                ..style
            },
        }));
        let mut frame = crate::blank(size);
        assert!(graphics.place(&mut frame, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        assert!(graphics.decorate_window(
            &mut frame,
            crate::Rect {
                x: 0,
                y: 0,
                width: size.cols,
                height: size.rows,
            },
            style,
            64,
        ));
        assert!(!graphics.joined_ready());
    }

    #[test]
    fn joined_requests_preserve_existing_materials_and_reopen_shared_worker_pixels() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let size = Size {
            cols: 60,
            rows: 20,
            cell_width: 4,
            cell_height: 8,
        };
        let style = material();
        graphics.prepare_with_decorations(&host, size, &[], &[style]);
        prepared(&mut graphics);
        let original_icon = Arc::clone(&graphics.ready[0].image);
        let original_material = Arc::clone(&graphics.decorations[0].image);
        let request = JoinedSurface {
            rects_px: [[60, 16, 180, 112], [20, 48, 66, 64]],
            style: DecorationStyle {
                kind: decoration::DecorationKind::RaisedSurface,
                inset_px: [0, 0],
                radius_px: 6,
                sigma_milli: 1200,
                offset_milli: [1400; 2],
                ..style
            },
        };
        graphics.prepare_joined(Some(request));
        assert!(!graphics.joined_ready());
        assert!(Arc::ptr_eq(&original_icon, &graphics.ready[0].image));
        assert!(Arc::ptr_eq(
            &original_material,
            &graphics.decorations[0].image
        ));
        prepared(&mut graphics);
        assert!(graphics.joined_ready());
        let original = Arc::clone(graphics.joined.as_ref().unwrap());
        graphics.prepare_joined(None);
        assert!(!graphics.joined_ready());
        graphics.prepare_joined(Some(request));
        assert!(graphics.joined_ready());
        assert!(Arc::ptr_eq(&original, graphics.joined.as_ref().unwrap()));
        assert!(Arc::ptr_eq(
            &original_material,
            &graphics.decorations[0].image
        ));
    }
    #[test]
    fn presentation_toggle_retains_cached_pixels_and_never_overrides_capability_loss() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let mut host = host();
        let size = Size {
            cols: 12,
            rows: 8,
            ..size(10)
        };
        let rect = crate::Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        let geometry = DecorationGeometry {
            bounds_px: [0, 0, 120, 160],
            clip_px: [0, 0, 120, 160],
        };
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        prepared(&mut graphics);
        let mut first = crate::blank(size);
        crate::text(&mut first, 1, 1, "native body", false);
        assert!(graphics.place(&mut first, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        assert!(graphics.decorate_window(&mut first, rect, material(), 64));
        let icon = Arc::clone(&first.images[0]);
        let atlas = Arc::clone(&first.images[1]);
        let work = graphics.shared.state.lock().unwrap().work;

        assert!(graphics.set_enabled(false));
        let generation = graphics.shared.generation.load(Ordering::Acquire);
        // Disabled preparation must not enqueue even a changed raster request.
        for width in [11, 12, 10] {
            graphics.prepare_with_decorations(
                &host,
                Size {
                    cell_width: width,
                    ..size
                },
                &[ColorSource::Rgb([1, 2, 3])],
                &[DecorationStyle {
                    surface: [90; 3],
                    ..material()
                }],
            );
        }
        assert_eq!(
            graphics.shared.generation.load(Ordering::Acquire),
            generation
        );
        let state = graphics.shared.state.lock().unwrap();
        assert!(state.desired.is_none());
        assert!(state.published.is_none());
        assert_eq!(state.work, work);
        drop(state);
        assert!(!graphics.set_enabled(false));
        assert!(host.graphics.supported());
        // Existing application content/resources are never removed or changed.
        let mut native = first.clone();
        assert!(!graphics.place(&mut native, 7, [0, 0], [0, 0], ColorSource::Default, 2));
        assert!(!graphics.decorate_window(&mut native, rect, material(), 128));
        assert!(!graphics.decorate_window_clipped(&mut native, rect, material(), 128, &[]));
        assert!(!graphics.decorate_window_with_geometry(
            &mut native,
            rect,
            material(),
            128,
            &[],
            geometry,
        ));
        assert_eq!(native, first);

        assert!(graphics.set_enabled(true));
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        prepared(&mut graphics);
        let mut restored = crate::blank(size);
        assert!(graphics.place(&mut restored, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        assert!(graphics.decorate_window(&mut restored, rect, material(), 64));
        assert!(Arc::ptr_eq(&icon, &restored.images[0]));
        assert!(Arc::ptr_eq(&atlas, &restored.images[1]));
        assert_eq!(
            graphics
                .shared
                .state
                .lock()
                .unwrap()
                .work
                .decoration_rasters,
            work.decoration_rasters
        );

        // Toggling back on is a preference, not fabricated capability evidence.
        host.graphics = crate::GraphicsProbe::default();
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        graphics.set_enabled(false);
        graphics.set_enabled(true);
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        let mut plain = crate::blank(size);
        let original = plain.clone();
        assert!(!graphics.place(&mut plain, 7, [0, 0], [0, 0], ColorSource::Default, 1));
        assert!(!graphics.decorate_window(&mut plain, rect, material(), 64));
        assert_eq!(plain, original);
        assert!(!host.graphics.supported());
        assert!(graphics.shared.state.lock().unwrap().desired.is_none());
    }

    #[test]
    fn disabling_revokes_an_undrained_worker_publication() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        graphics.prepare_with_decorations(&host, size(10), &[], &[material()]);
        let mut poll = libc::pollfd {
            fd: graphics.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(graphics.shared.state.lock().unwrap().published.is_some());
        graphics.set_enabled(false);
        assert!(!graphics.drain().unwrap());
        assert!(graphics.ready.is_empty());
        assert!(graphics.decorations.is_empty());
        graphics.set_enabled(true);
        graphics.prepare_with_decorations(&host, size(10), &[], &[material()]);
        prepared(&mut graphics);
        assert!(!placed(&graphics, 10).images.is_empty());
        assert_eq!(
            graphics
                .shared
                .state
                .lock()
                .unwrap()
                .work
                .decoration_rasters,
            1
        );
    }

    #[test]
    fn large_many_windows_share_sparse_atlas_and_screen_resize_is_ready_immediately() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let large = Size {
            cols: 240,
            rows: 72,
            cell_width: 10,
            cell_height: 20,
        };
        graphics.prepare_with_decorations(&host, large, &[], &[material()]);
        prepared(&mut graphics);
        let mut frame = crate::blank(large);
        for index in 0..32 {
            assert!(graphics.decorate_window(
                &mut frame,
                crate::Rect {
                    x: index % 8 * 30,
                    y: index / 8 * 18,
                    width: 29,
                    height: 17,
                },
                material(),
                u32::from(index) * 8
            ));
        }
        assert_eq!(frame.images.len(), 1);
        let [width, height] = decoration::atlas_size(material(), [10, 20]).unwrap();
        assert_eq!(frame.images[0].pixels.len(), (width * height * 4) as usize);
        assert_eq!(frame.placements.len(), 32 * 8);
        let original = Arc::clone(&frame.images[0]);
        let smaller = Size {
            cols: 120,
            rows: 40,
            ..large
        };
        graphics.prepare_with_decorations(&host, smaller, &[], &[material()]);
        let mut resized = crate::blank(smaller);
        assert!(graphics.decorate_window(
            &mut resized,
            crate::Rect {
                x: 0,
                y: 0,
                width: 120,
                height: 40,
            },
            material(),
            1
        ));
        assert!(Arc::ptr_eq(&original, &resized.images[0]));
    }
    #[test]
    fn finite_raised_materials_are_prewarmed_and_duplicate_variants_are_not_admitted() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let size = Size {
            cols: 80,
            rows: 24,
            ..size(10)
        };
        let pane = material();
        let shadow = DecorationStyle {
            kind: decoration::DecorationKind::Raised,
            ..pane
        };
        let guide = |background| DecorationStyle {
            kind: decoration::DecorationKind::RaisedSurface,
            background,
            ..shadow
        };
        let materials = [
            pane,
            shadow,
            guide([30; 3]),
            guide([30, 40, 90]),
            guide([90, 80, 30]),
            guide([45; 3]),
            guide([30, 70, 80]),
            guide([70, 30, 30]),
            guide([30, 70, 30]),
            guide([70, 60, 30]),
            guide([30, 40, 100]),
        ];
        graphics.prepare_with_decorations(&host, size, &[], &materials);
        prepared(&mut graphics);
        let generation = graphics.shared.generation.load(Ordering::Acquire);
        let work = graphics
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .work;
        assert_eq!(work.decoration_rasters, materials.len());
        assert_eq!(work.decoration_entries, materials.len());
        // Mode changes select already prepared materials; none schedules work.
        for style in materials[2..].iter().copied().chain([materials[2]]) {
            let mut frame = crate::graphics_frame(size);
            assert!(graphics.decorate_window(
                &mut frame,
                crate::Rect {
                    x: 4,
                    y: 4,
                    width: 30,
                    height: 10
                },
                style,
                0,
            ));
        }
        for cols in [60, 120, 80] {
            graphics.prepare_with_decorations(&host, Size { cols, ..size }, &[], &materials);
        }
        assert_eq!(
            graphics.shared.generation.load(Ordering::Acquire),
            generation
        );
        assert_eq!(
            graphics
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .work,
            work,
        );

        let mut deduplicated = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let repeated = [pane, shadow, materials[2], materials[2], materials[2]];
        deduplicated.prepare_with_decorations(&host, size, &[], &repeated);
        prepared(&mut deduplicated);
        let generation = deduplicated.shared.generation.load(Ordering::Acquire);
        let work = deduplicated
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .work;
        assert_eq!(work.decoration_rasters, 3);
        assert_eq!(work.decoration_entries, 3);
        deduplicated.prepare_with_decorations(&host, size, &[], &repeated[..3]);
        assert_eq!(
            deduplicated.shared.generation.load(Ordering::Acquire),
            generation
        );
    }
    #[test]
    fn material_work_is_bounded_and_screen_resize_does_not_schedule_it() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let host = host();
        let work = |graphics: &SvgGraphics| {
            graphics
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .work
        };
        let size = Size {
            cols: 120,
            rows: 40,
            ..size(10)
        };
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        prepared(&mut graphics);
        let cold = work(&graphics);
        assert_eq!(cold.decoration_rasters, 1);
        assert_eq!(cold.decoration_hits, 0);
        assert_eq!(cold.decoration_entries, 1);
        let generation = graphics.shared.generation.load(Ordering::Acquire);
        for cols in [80, 100, 120, 180, 240, 120] {
            graphics.prepare_with_decorations(&host, Size { cols, ..size }, &[], &[material()]);
        }
        assert_eq!(
            graphics.shared.generation.load(Ordering::Acquire),
            generation
        );
        assert_eq!(work(&graphics), cold);

        // A material revisit reuses pixels; a new material computes once.
        let mut changed = material();
        changed.surface = [40; 3];
        graphics.prepare_with_decorations(&host, size, &[], &[changed]);
        prepared(&mut graphics);
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        prepared(&mut graphics);
        assert_eq!(work(&graphics).decoration_rasters, 2);
        assert_eq!(work(&graphics).decoration_hits, 1);

        // More unique materials than the entry budget must evict, not grow.
        for value in 50..50 + MAX_DECORATION_CACHE as u8 {
            changed.surface = [value; 3];
            graphics.prepare_with_decorations(&host, size, &[], &[changed]);
            prepared(&mut graphics);
            let current = work(&graphics);
            assert!(current.decoration_entries <= MAX_DECORATION_CACHE);
            assert!(current.decoration_bytes <= MAX_DECORATION_BYTES);
        }
        let before = work(&graphics).decoration_rasters;
        graphics.prepare_with_decorations(&host, size, &[], &[material()]);
        prepared(&mut graphics);
        assert_eq!(work(&graphics).decoration_rasters, before + 1);
    }
    #[test]
    fn material_and_cell_changes_revoke_old_pixels_and_capability_loss_is_plain() {
        let mut graphics = SvgGraphics::new(ASSETS, 2, 1).unwrap();
        let mut host = host();
        let size = Size {
            cols: 12,
            rows: 8,
            cell_width: 10,
            cell_height: 20,
        };
        let rect = crate::Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 8,
        };
        let mut style = material();
        graphics.prepare_with_decorations(&host, size, &[], &[style]);
        prepared(&mut graphics);
        let mut first = crate::blank(size);
        assert!(graphics.decorate_window(&mut first, rect, style, 1));
        style.surface = [210, 180, 160];
        graphics.prepare_with_decorations(&host, size, &[], &[style]);
        let mut pending = crate::blank(size);
        assert!(!graphics.decorate_window(&mut pending, rect, style, 1));
        prepared(&mut graphics);
        assert!(graphics.decorate_window(&mut pending, rect, style, 1));
        assert_ne!(first.images[0].key(), pending.images[0].key());
        let resized = Size {
            cell_width: 11,
            ..size
        };
        graphics.prepare_with_decorations(&host, resized, &[], &[style]);
        let mut frame = crate::blank(resized);
        assert!(!graphics.decorate_window(&mut frame, rect, style, 1));
        prepared(&mut graphics);
        assert!(graphics.decorate_window(&mut frame, rect, style, 1));
        host.graphics = crate::GraphicsProbe::default();
        graphics.prepare_with_decorations(&host, resized, &[], &[style]);
        let mut plain = crate::blank(resized);
        let original = plain.clone();
        assert!(!graphics.decorate_window(&mut plain, rect, style, 1));
        assert_eq!(plain, original);
    }
}
