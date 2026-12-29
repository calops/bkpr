//! Draws one widget's scenes on the GPU. It never sees the script.
//!
//! Usage: `bkpr-widget-gpu [CACHE [fill]]`. `CACHE` is a directory with what was
//! compiled in earlier runs, which saves most of the starting time. It is only read:
//! `fill` prepares it and exits, without reading any input.
//!
//! The process gives up all files but the graphics driver's, starts that driver, gives up
//! sockets and new processes, and then writes one byte: 0, or 2 if the cache should be
//! filled. From there on, each request is the surface's width and height, whether to send
//! the whole picture (0 or 1), a length (4 x u32) and one encoded scene. The reply is a
//! status byte (0 drawn, 1 refused), then either a u32 count of changed rectangles, each
//! 4 x u32 and its RGBA pixels, or a u32 length and UTF-8 text. Integers are
//! little-endian.
use bkpr_widget_host::{MAX_SIDE, changes, sandbox, scene, straight};
use rune::render::{Gpu, OFFSCREEN_FORMAT, Offscreen, Renderer};
use rune_core::fx::FxBuildHasher;
use rune_paint::{
    ATLAS_SIZE, AtlasCpuResidency, GlyphAtlas, OutlineBacking, OutlineSupport, OutlineSurface,
    QueuedFill, ResidentTileEntry,
};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Compiling the drawing programs takes longer than this without a cache.
const COMPILING: Duration = Duration::from_millis(250);

struct Painter {
    gpu: Gpu,
    renderer: Renderer,
    target: Option<Offscreen>,
    masks: Masks,
    shown: Vec<u8>,
    compiled_in: Duration,
}

impl Painter {
    fn new() -> Self {
        let gpu = Gpu::headless();
        let started = Instant::now();
        let renderer = Renderer::new(&gpu.device, OFFSCREEN_FORMAT);
        Self {
            gpu,
            renderer,
            target: None,
            masks: Masks::default(),
            shown: Vec::new(),
            compiled_in: started.elapsed(),
        }
    }

    /// Draw a checked scene and append what changed.
    fn draw(&mut self, scene: &scene::Reader, (width, height): (u32, u32), out: &mut Vec<u8>) {
        let (device, queue) = (&self.gpu.device, &self.gpu.queue);
        let fits = |target: &Offscreen| (target.width, target.height) == (width, height);
        if !self.target.as_ref().is_some_and(fits) {
            self.target = Some(Offscreen::new(device, width, height));
            self.shown.clear();
        }
        let target = self.target.as_ref().expect("sized");
        self.masks.follow(&scene.pages);
        self.renderer.set_fade_stops(scene.fade_stops);
        self.renderer.set_spatial_nodes(&scene.nodes);
        self.renderer.prepare_offscreen_instances(
            device,
            queue,
            &mut self.masks,
            &scene.records,
            (width, height),
        );
        let mut encoder = device.create_command_encoder(&Default::default());
        self.renderer.draw(&mut encoder, &target.view, [0.0; 4]);
        target.copy(&mut encoder);
        let _ = self.renderer.submit(queue, encoder);
        let pixels = target.read(device);
        let rects = changes(&self.shown, &pixels, (width, height));
        out.extend((rects.len() as u32).to_le_bytes());
        for rect in rects {
            out.extend(rect.iter().flat_map(|side| side.to_le_bytes()));
            straight(&pixels, width, rect, |[r, g, b, a]| [r, g, b, a], out);
        }
        self.shown = pixels;
    }
}

#[expect(
    unsafe_code,
    reason = "sets up the process before it does anything else"
)]
fn main() -> std::io::Result<()> {
    let cache = std::env::args_os().nth(1).map(PathBuf::from);
    let fill = std::env::args_os()
        .nth(2)
        .is_some_and(|word| word == "fill");
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    // SAFETY: this process has no other thread yet that could read its environment.
    unsafe {
        std::env::set_var("WGPU_POWER_PREF", "high");
        std::env::set_var("MESA_SHADER_CACHE_DISABLE", "true");
        // Other programs' overlays have no business here.
        std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
        if let Some(cache) = &cache {
            // Rune checks what it reads there, driver version included. Drivers' own
            // caches don't work read-only.
            std::env::set_var("XDG_CACHE_HOME", cache);
            std::env::set_var("RUNE_PIPELINE_CACHE", "on");
        }
    }
    if fill {
        // SAFETY: a plain integer argument. Nothing handles the signal, so it ends the process.
        unsafe { libc::alarm(60) };
    }
    // SAFETY: the process has opened nothing yet; it only uses the standard streams.
    unsafe { sandbox::keep_gpu_files(cache.as_deref(), fill)? };
    let mut painter = Painter::new();
    let stale = cache.is_some() && painter.compiled_in > COMPILING;
    if painter.gpu.adapter.get_info().device_type == rune_gpu::DeviceType::Cpu {
        return Err(std::io::Error::other("no real GPU"));
    }
    // An empty picture first, so the driver loads what it needs while it still can.
    painter.draw(&scene::Reader::default(), (64, 64), &mut Vec::new());
    if fill {
        painter.gpu.flush_pipeline_cache();
        // Rune saves on threads of its own, and doesn't tell when they are done.
        std::thread::sleep(Duration::from_secs(3));
        return Ok(());
    }
    sandbox::enter_with_gpu()?;
    output.write_all(&[2 * u8::from(stale)])?;
    output.flush()?;
    let mut scene = scene::Reader::default();
    let (mut bytes, mut reply) = (Vec::new(), Vec::new());
    loop {
        let mut header = [0; 16];
        match input.read_exact(&mut header) {
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let number = |at| u32::from_le_bytes(header[at..at + 4].try_into().expect("4 bytes"));
        let (size, length) = ((number(0), number(4)), number(12) as usize);
        let sides = 1..=MAX_SIDE;
        if !sides.contains(&size.0) || !sides.contains(&size.1) || length > scene::MAX_BYTES {
            return Err(std::io::Error::other("malformed request"));
        }
        bytes.resize(length, 0);
        input.read_exact(&mut bytes)?;
        reply.clear();
        match scene.read(&bytes, size) {
            Ok(()) => {
                reply.push(0);
                if number(8) != 0 {
                    painter.shown.clear();
                }
                painter.draw(&scene, size, &mut reply);
            }
            Err(error) => {
                reply.push(1);
                reply.extend((error.len() as u32).to_le_bytes());
                reply.extend(error.as_bytes());
            }
        }
        output.write_all(&reply)?;
        output.flush()?;
    }
}

/// The scene's glyph masks as the renderer wants them: finished pictures, no outlines.
#[derive(Default)]
struct Masks {
    pages: Vec<Mask>,
    outlines: NoOutlines,
    caches: HashMap<u64, u64, FxBuildHasher>,
    tiles: HashMap<u64, ResidentTileEntry, FxBuildHasher>,
}

#[derive(Default)]
struct Mask {
    page: scene::Page,
    dirty: bool,
    drained: u64,
}

impl Masks {
    fn follow(&mut self, pages: &[scene::Page]) {
        self.pages.resize_with(pages.len(), Mask::default);
        for (mask, page) in self.pages.iter_mut().zip(pages) {
            if mask.page.revision != page.revision {
                mask.page.clone_from(page);
                mask.dirty = true;
            }
        }
    }

    fn rows(&self, page: usize) -> u32 {
        let texels = self
            .pages
            .get(page)
            .map_or(0, |mask| mask.page.texels.len());
        texels as u32 / ATLAS_SIZE
    }
}

#[rustfmt::skip]
impl GlyphAtlas for Masks {
    fn invalidate(&mut self) { self.resend_rows(); }
    fn resend_rows(&mut self) { (0..self.pages.len()).for_each(|page| self.resend_page(page)); }
    fn resend_page(&mut self, page: usize) {
        if let Some(mask) = self.pages.get_mut(page) { mask.dirty = !mask.page.texels.is_empty(); }
    }
    fn take_dirty_rect(&mut self, page: usize) -> Option<(u32, u32, u32, u32)> {
        let rows = self.rows(page);
        let mask = self.pages.get_mut(page)?;
        mask.drained = mask.page.revision;
        (std::mem::take(&mut mask.dirty) && rows > 0).then_some((0, 0, ATLAS_SIZE, rows))
    }
    fn page_rows(&self, page: usize) -> u32 { self.rows(page) }
    fn page_count(&self) -> usize { self.pages.len().max(1) }
    fn overflow_page_count(&self) -> usize { self.page_count() - 1 }
    fn page_data(&self, page: usize) -> Option<&[u8]> { self.pages.get(page).map(|mask| &mask.page.texels[..]) }
    fn resets(&self) -> u64 { 0 }
    fn global_clock(&self) -> u64 { 0 }
    fn rows_uploaded(&mut self, _: usize, _: (u32, u32)) {}
    fn has_pending_fills(&self) -> bool { false }
    fn flush_cpu_only_fills(&mut self) -> bool { false }
    fn flush_all_fills_on_cpu(&mut self) -> bool { false }
    fn take_fills(&mut self) -> Vec<(usize, Vec<QueuedFill>)> { Vec::new() }
    fn invalidate_outlines(&mut self) {}
    fn has_gpu_masks_on_page(&self, _: usize) -> bool { false }
    fn ensure_cpu_outlines(&mut self) -> bool { true }
    fn gpu_fills_with_unavailable(&self) -> (Vec<(u16, [u32; 4], Vec<u8>)>, usize) { (Vec::new(), 0) }
    fn gpu_page_evictable(&self, _: usize) -> bool { false }
    fn page_epoch(&self, _: usize) -> u64 { 0 }
    fn page_needs_full_resend(&self, _: usize) -> bool { false }
    fn page_content_rev(&self, page: usize) -> u64 { self.pages.get(page).map_or(0, |mask| mask.page.revision) }
    fn page_drained_rev(&self, page: usize) -> u64 { self.pages.get(page).map_or(0, |mask| mask.drained) }
    fn page_has_pending_fills(&self, _: usize) -> bool { false }
    fn page_needs_upload(&self, page: usize) -> bool { self.pages.get(page).is_some_and(|mask| mask.dirty) }
    fn merge_sparse_into_cpu_page(&mut self, _: usize) {}
    fn release_cpu_pages(&mut self) {}
    fn drain_sparse_uploads(&mut self, _: usize, _: bool, _: &mut Vec<u8>, _: &mut dyn FnMut(u32, u32, u32, u32, &[u8])) -> bool { false }
    fn page_used_rows(&self, page: usize) -> u32 { self.rows(page) }
    fn cpu_residency(&self) -> AtlasCpuResidency { AtlasCpuResidency::default() }
    fn lcd(&self) -> bool { false }
    fn lcd_wanted(&self) -> bool { false }
    fn outlines(&self) -> &dyn OutlineSurface { &self.outlines }
    fn outlines_mut(&mut self) -> &mut dyn OutlineSurface { &mut self.outlines }
    fn resident_caches_mut(&mut self) -> &mut HashMap<u64, u64, FxBuildHasher> { &mut self.caches }
    fn resident_cache_tiles_mut(&mut self) -> &mut HashMap<u64, ResidentTileEntry, FxBuildHasher> { &mut self.tiles }
}

#[derive(Default)]
struct NoOutlines;

#[rustfmt::skip]
impl OutlineSurface for NoOutlines {
    fn backing(&self) -> OutlineBacking { OutlineBacking::Cpu }
    fn set_backing(&mut self, _: OutlineBacking) -> bool { false }
    fn has_full_cpu_texels(&self) -> bool { true }
    fn gpu_uploaded_texels(&self) -> usize { 0 }
    fn gpu_uploaded_rows(&self) -> u32 { 0 }
    fn used_len(&self) -> usize { 0 }
    fn cpu_texel_bytes(&self) -> usize { 0 }
    fn has_records(&self) -> bool { false }
    fn support(&self) -> OutlineSupport { OutlineSupport::MasksOnly }
    fn set_support(&mut self, _: OutlineSupport) {}
    fn limit_rows(&mut self, _: u32) {}
    fn rows(&self) -> u32 { 0 }
    fn has_dirty_texels(&self) -> bool { false }
    fn clear_dirty(&mut self) {}
    fn invalidate(&mut self) -> bool { false }
    fn drain_dirty_rects(&mut self, _: &mut dyn FnMut(u32, u32, u32, u32, &[u8])) {}
}
