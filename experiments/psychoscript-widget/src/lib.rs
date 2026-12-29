//! Hosts one PsychoScript widget and paints it to RGBA pixels without a window or GPU.
use rune::render::cpu_boot::{CpuPainter, Scene, Target};
use rune::{Cx, El, Runtime, Tx, col};
use rune_paint::{ATLAS_SIZE, OutlineSupport};
use rune_psychoscript::{LogLevel, Script, ScriptOptions, Sources, Val};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

#[cfg(target_os = "android")]
#[expect(
    unsafe_code,
    reason = "JNI entry points of a process that owns what it is given"
)]
mod android;
mod chart;
mod draw;
#[expect(unsafe_code, reason = "closes descriptors that it does not own")]
pub mod sandbox;
pub mod scene;
pub mod serve;
pub mod theme;
pub mod wire;

pub use wire::{MAX_RECTS, MAX_SIDE, MAX_SOURCE};

/// Per-entry script time budget.
pub const SCRIPT_TIME: Duration = Duration::from_millis(50);
/// Reachable script heap budget.
pub const SCRIPT_HEAP: usize = 16 << 20;

/// What changed since the previous frame.
pub struct Painted {
    /// Changed rectangles, each `[x0, y0, x1, y1)`; empty when nothing changed.
    pub dirty: Vec<[u32; 4]>,
    /// Delay before the widget needs another frame; `None` when it is at rest.
    pub next: Option<Duration>,
    /// Height the content takes at the current layout width, in layout points.
    pub height: f32,
}

/// One script, its retained layout and its pixels.
pub struct Widget {
    rt: Runtime<Script>,
    theme: theme::Theme,
    painter: CpuPainter,
    bgra: Vec<u8>,
    scenes: scene::Writer,
    size: (u32, u32),
    scale: f32,
}

/// Time one frame spends on running late timers one by one. Rune renders after each, so a
/// slow script could otherwise never catch up.
const CATCH_UP: Duration = Duration::from_millis(8);
/// Shortest time between two of those, in seconds, for timers without a delay.
const SHORTEST_TICK: f64 = 0.004;
/// Gets a step past the timer it is meant for, in seconds.
const PAST: f64 = 1e-6;

/// Added to every wait. The script reads its own clock, so a frame right on time can be some
/// microseconds early, and would wait for a whole other frame.
const SLACK: Duration = Duration::from_micros(250);

thread_local! {
    /// Laid-out content height in points. Rune takes plain functions, and one process runs
    /// one widget on one thread.
    static HEIGHT: Cell<f32> = const { Cell::new(0.0) };
    /// When the runtime last polled the script, on the clock its timers use.
    static CLOCK: Cell<f64> = const { Cell::new(0.0) };
    /// The script isn't polled before this time. Rune splits a long step into many polls.
    static QUIET_UNTIL: Cell<f64> = const { Cell::new(0.0) };
    /// The script must render again although nothing in it changed.
    static RESTYLED: Cell<bool> = const { Cell::new(false) };
}

/// Lay the script out at its own height, in a column as large as the surface.
fn view(script: &Script, cx: &mut Cx<Script>) -> El {
    let content = col()
        .w_full()
        .child(script.view(cx))
        .on_layout_any_exact(|[.., height], tx| {
            HEIGHT.set(height);
            tx.live_only();
        });
    col().w_full().h_full().child(content)
}

fn poll(script: &mut Script, now: f64, tx: &mut Tx) -> bool {
    CLOCK.set(now);
    let changed = now >= QUIET_UNTIL.get() && script.poll(now, tx);
    RESTYLED.take() || changed
}

impl Widget {
    /// Load one script. It gets Rune's own modules, and from Bkpr only drawing nodes and
    /// `performance.now()`: milliseconds on the clock its timers use, which stops with them.
    pub fn new(source: &str) -> Self {
        let theme = theme::Theme::default();
        let options = ScriptOptions::new()
            .time_limit(SCRIPT_TIME)
            .memory_limit(SCRIPT_HEAP)
            .palette(theme.palette())
            .node(draw::draw())
            .node(draw::mermaid())
            .node(draw::tilt())
            .node(chart::chart())
            .setup(|host| {
                let ctx = host.ctx();
                let now = ctx.new_local_fn("now", |_, _| Ok(Val::Num(CLOCK.get() * 1000.0)));
                let performance = ctx.new_object(1);
                ctx.obj_set_str(performance, "now", now);
                host.global("performance", performance);
                // A failed render is only logged, so an error line has to mean a failure.
                // What the script logs itself isn't one, and nothing shows it.
                let ctx = host.ctx();
                let console = ctx.new_object(5);
                for name in ["debug", "log", "info", "warn", "error"] {
                    let ignore = ctx.new_local_fn(name, |_, _| Ok(Val::UNDEFINED));
                    ctx.obj_set_str(console, name, ignore);
                }
                host.global("console", console);
                Ok(())
            });
        draw::PROBLEM.set(None);
        draw::WIDTH.set(0.0);
        chart::HOVERED.take();
        CLOCK.set(0.0);
        QUIET_UNTIL.set(0.0);
        let script = Script::with_options("widget", Sources::single(source), options);
        let mut rt = Runtime::new(script, view, (1.0, 1.0), theme.env());
        rt.poll = Some(poll);
        // Text always draws from finished masks, which both painters understand.
        rt.text
            .atlas
            .outlines
            .set_support(OutlineSupport::MasksOnly);
        Self {
            rt,
            theme,
            painter: CpuPainter::new(1),
            bgra: Vec::new(),
            scenes: scene::Writer::default(),
            size: (0, 0),
            scale: 1.0,
        }
    }

    /// Set the surface size in pixels, the pixels per layout point and the width to lay
    /// out for in points.
    pub fn resize(&mut self, (width, height): (u32, u32), scale: f32, layout: f32) {
        assert!((1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height));
        assert!(wire::SCALES.contains(&scale) && layout > 0.0);
        self.size = (width, height);
        self.scale = scale;
        // Free the old surface first: the process can't hold two of the largest.
        self.bgra = Vec::new();
        self.bgra = vec![0; width as usize * height as usize * 4];
        self.painter.forget();
        if draw::WIDTH.replace(layout) != layout {
            // Diagrams without a width of their own follow it.
            self.restyle();
        }
        self.rt.set_viewport((layout, height as f32 / scale), scale);
    }

    /// Use other theme colors from the next frame on. The script keeps its state.
    pub fn set_theme(&mut self, theme: theme::Theme) {
        self.theme = theme;
        self.rt.set_system_dark(theme.env().system_dark);
        self.restyle();
    }

    /// Render the script again on the next frame. Rune keeps what it returned until the script
    /// or its palette changes, so set the palette even if it is the same.
    fn restyle(&mut self) {
        self.rt.state.set_palette(self.theme.palette());
        RESTYLED.set(true);
    }

    /// Move the pointer to a surface pixel.
    pub fn pointer_move(&mut self, x: i32, y: i32) {
        self.rt
            .pointer_move(x as f32 / self.scale, y as f32 / self.scale);
    }

    /// Press the primary button at a surface pixel.
    pub fn pointer_down(&mut self, x: i32, y: i32) {
        self.pointer_move(x, y);
        self.rt
            .pointer_down(x as f32 / self.scale, y as f32 / self.scale);
    }

    /// Release the primary button, possibly outside the surface.
    pub fn pointer_up(&mut self, x: i32, y: i32) {
        self.rt
            .pointer_up(x as f32 / self.scale, y as f32 / self.scale);
    }

    /// Clear hover after the pointer leaves the surface.
    pub fn pointer_leave(&mut self) {
        self.rt.pointer_leave();
    }

    /// The first script failure, if any. A failed render only logs and draws Rune's
    /// error card, so `Script::error` alone would miss it.
    pub fn error(&self) -> Option<String> {
        let script = &self.rt.state;
        let problem = draw::PROBLEM.with_borrow(Clone::clone);
        problem
            .or_else(|| script.error().map(|error| error.to_string()))
            .or_else(|| {
                script
                    .log()
                    .iter()
                    .find(|line| line.level == LogLevel::Error)
                    .map(|line| line.message.to_string())
            })
    }

    /// Let `dt` pass before the inputs that follow, without drawing. A script dates its new
    /// timers by real time, so they'd come late if its clock were behind.
    pub fn pass(&mut self, dt: Duration) {
        self.run(dt);
    }

    /// Let `dt` pass out of sight. It ends at the script's next timer: after an hour away, a
    /// widget goes on from where it was instead of running every tick it missed.
    pub fn pause(&mut self, dt: Duration) {
        let dt = dt.as_secs_f64();
        let due = self.rt.state.next_deadline();
        let left = due.map_or(dt, |due| (due - CLOCK.get()).max(0.0) + PAST);
        self.rt.frame(dt.min(left));
    }

    /// Let all of `dt` pass, running each timer when it is due so that late frames don't add
    /// up. If that takes too long, the rest passes at once: every timer then runs at most
    /// once more, and the clock still ends up right.
    fn run(&mut self, dt: Duration) -> bool {
        let start = Instant::now();
        let mut left = dt.as_secs_f64();
        while let Some(due) = self.rt.state.next_deadline() {
            let step = (due - CLOCK.get()).max(SHORTEST_TICK) + PAST;
            if step >= left {
                break;
            }
            if start.elapsed() > CATCH_UP {
                QUIET_UNTIL.set(CLOCK.get() + left - PAST);
                break;
            }
            self.rt.frame(step);
            left -= step;
        }
        let more = self.rt.frame(left);
        QUIET_UNTIL.set(0.0);
        more
    }

    /// Advance by `dt`. Returns when the next frame is wanted.
    fn advance(&mut self, dt: Duration) -> Result<Option<Duration>, String> {
        let mut more = self.run(dt);
        if HEIGHT.get() == 0.0 {
            // Layout handlers report on the frame after the first layout.
            more = self.rt.frame(0.0);
        }
        if let Some(error) = self.error() {
            return Err(error);
        }
        Ok(if more || self.rt.loops_shown() {
            Some(Duration::ZERO)
        } else {
            // The runtime forgets a script's timer when a frame comes just after it was due.
            let due = self.rt.state.next_deadline();
            let left = due.map(|due| (due - CLOCK.get()).max(0.0));
            let timer = left.and_then(|left| Duration::try_from_secs_f64(left).ok());
            let next = timer.into_iter().chain(self.rt.next_wake()).min();
            next.map(|next| next + SLACK)
        })
    }

    /// Advance by `dt` and append the frame as a [`scene`] instead of painting it.
    /// `Ok(None)` means a scene can't hold it.
    pub fn scene(&mut self, dt: Duration, out: &mut Vec<u8>) -> Result<Option<Painted>, String> {
        let next = self.advance(dt)?;
        self.painter.fill_masks(&mut self.rt.text.atlas);
        let rt = &self.rt;
        if !rt.srgb_blend()
            || !rt.layer_masks().is_empty()
            || !rt.layer_motion_blurs().is_empty()
            || !rt.layer_scroll_fade_blurs().is_empty()
            || !rt.layer_drop_shadows().is_empty()
            || !rt.element_shaders().is_empty()
        {
            return Ok(None);
        }
        let atlas = &rt.text.atlas;
        let pages = (0..atlas.page_count()).map(|page| {
            let used = (atlas.page_rows(page) * ATLAS_SIZE) as usize;
            let mut texels = match atlas.page_data(page) {
                Some(texels) if !texels.is_empty() => texels.to_vec(),
                _ => atlas.read_page_alpha(page),
            };
            texels.resize(used, 0);
            texels
        });
        let (records, nodes) = (rt.instances(), rt.spatial_nodes());
        let written = self
            .scenes
            .write(records, nodes, rt.fade_stops(), pages, out);
        Ok(written.ok().map(|()| Painted {
            dirty: Vec::new(),
            next,
            height: HEIGHT.get(),
        }))
    }

    /// Advance by `dt` and repaint what changed. `Ok(None)` means only a GPU can draw it.
    pub fn frame(&mut self, dt: Duration) -> Result<Option<Painted>, String> {
        // This comes before any new GPU process, which has no masks yet.
        self.scenes = scene::Writer::default();
        let next = self.advance(dt)?;
        self.painter.fill_masks(&mut self.rt.text.atlas);
        let (width, height) = self.size;
        let nodes = self.rt.spatial_nodes();
        let mut scene = Scene::new(
            self.rt.instances(),
            &self.rt.text.atlas,
            &self.rt.images,
            self.size,
            [0.0; 4],
        )
        .srgb_blend(self.rt.srgb_blend())
        .fade_stops(self.rt.fade_stops())
        .font_smoothing(self.rt.font_smoothing());
        if !nodes.is_empty() {
            scene = scene.spatial_nodes(nodes);
        }
        let mut target = Target::new(&mut self.bgra, width, height);
        let Ok(painted) = self.painter.paint(&scene, &mut target) else {
            return Ok(None);
        };
        let mut dirty = painted.rects;
        dirty.retain(|r| r[0] < r[2] && r[1] < r[3]);
        let area = |r: &[u32; 4]| u64::from(r[2] - r[0]) * u64::from(r[3] - r[1]);
        if dirty.len() > MAX_RECTS
            || dirty.iter().map(area).sum::<u64>() > u64::from(width) * u64::from(height)
        {
            dirty = vec![[0, 0, width, height]];
        }
        Ok(Some(Painted {
            dirty,
            height: HEIGHT.get(),
            next,
        }))
    }

    /// Append one rectangle of the surface as tightly packed straight-alpha RGBA.
    pub fn copy_rgba(&self, rect: [u32; 4], out: &mut Vec<u8>) {
        let width = self.size.0;
        straight(&self.bgra, width, rect, |[b, g, r, a]| [r, g, b, a], out);
    }
}

/// Append one rectangle of premultiplied pixels as straight-alpha RGBA. `order` turns a
/// source pixel into RGBA.
pub fn straight(
    pixels: &[u8],
    width: u32,
    [x0, y0, x1, y1]: [u32; 4],
    order: impl Fn([u8; 4]) -> [u8; 4],
    out: &mut Vec<u8>,
) {
    let pixels = pixels.as_chunks::<4>().0;
    out.reserve(((x1 - x0) * (y1 - y0) * 4) as usize);
    for y in y0..y1 {
        let row = (y * width) as usize;
        out.extend(
            pixels[row + x0 as usize..row + x1 as usize]
                .iter()
                .flat_map(|&pixel| {
                    let [r, g, b, a] = order(pixel);
                    match a {
                        255 => [r, g, b, a],
                        0 => [0; 4],
                        _ => {
                            let part = |c: u8| (u32::from(c) * 255 / u32::from(a)).min(255) as u8;
                            [part(r), part(g), part(b), a]
                        }
                    }
                }),
        );
    }
}

/// Rectangles covering every pixel that differs, or everything if the sizes do.
pub fn changes(old: &[u8], new: &[u8], (width, height): (u32, u32)) -> Vec<[u32; 4]> {
    if old.len() != new.len() {
        return vec![[0, 0, width, height]];
    }
    const TILE: u32 = 64;
    let mut rects: Vec<[u32; 4]> = Vec::new();
    let mut bands = Vec::new();
    for top in (0..height).step_by(TILE as usize) {
        let bottom = (top + TILE).min(height);
        let start = rects.len();
        for left in (0..width).step_by(TILE as usize) {
            let right = (left + TILE).min(width);
            let differs = (top..bottom).any(|y| {
                let at = |x: u32| (y as usize * width as usize + x as usize) * 4;
                old[at(left)..at(right)] != new[at(left)..at(right)]
            });
            match rects[start..].last_mut() {
                Some(last) if differs && last[2] == left => last[2] = right,
                _ if differs => rects.push([left, top, right, bottom]),
                _ => {}
            }
        }
        if let (Some(first), Some(last)) = (rects.get(start), rects.last()) {
            bands.push([first[0], top, last[2], bottom]);
        }
    }
    if rects.len() > MAX_RECTS {
        bands
    } else {
        rects
    }
}

#[cfg(test)]
mod tests;
