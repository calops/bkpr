//! A PsychoScript attachment drawn in place of its reference in a post.
//!
//! Nothing is fetched or run until the user presses Run on that reference.
//! `bkpr-widget-host` then runs the script in its own sandboxed process and paints
//! pixels. A worker thread per widget asks it for each frame, so a hidden widget gets no
//! requests and uses no CPU. Run is offered only once `probe` found that it can work.

use anyhow::{Context, Result};
use bkpr_protocol::{
    Frame, Operation, PixelFormat, Size,
    channels::{AttachmentDescriptor, ChannelId},
};
use bkpr_tui_framework::{
    PreparedTransport, Rect, Theme, graphics_frame,
    pixel_view::{Fit, PixelUpdate, TileDamage, View},
    safe_text,
};
use bkpr_widget_client::{
    Encoded, Encoder, Input, Limits, MAX_SOURCE_BYTES, OUTSIDE, PixelBudget, Presentation, Program,
    SCALES, Script, Surface, Update, Worker, runnable, source, trusted,
};
use std::{
    ffi::OsStr,
    os::{fd::RawFd, unix::fs::DirBuilderExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

pub(super) use bkpr_widget_client::is_widget;

use super::{App, Background};
use crate::{
    appearance::widget_colors, attachment_desktop::cache_root, channel_files::TransferClient,
    transport::Endpoint,
};

/// Most widgets running at once in this client.
const MAX_RUNNING: usize = 8;
/// Scene identities of the running widgets' tiles.
pub(super) const SURFACES: [&str; MAX_RUNNING] = [
    "ui:chat-widget-0",
    "ui:chat-widget-1",
    "ui:chat-widget-2",
    "ui:chat-widget-3",
    "ui:chat-widget-4",
    "ui:chat-widget-5",
    "ui:chat-widget-6",
    "ui:chat-widget-7",
];
/// Said about a widget that is ready to run.
pub(super) const IDLE: &str = "can't use files, the network or Bkpr";
/// Fewest rows that can show a widget, below its control line.
const MIN_ROWS: u16 = 3;
/// Most rows a widget gets in the chat. Taller content is scaled down.
const MAX_ROWS: u16 = 24;
/// References whose buttons are offered at once; each painted button needs its own slot.
pub(super) const CONTROLS: usize = 16;
const MAX_COLUMNS: u16 = 72;
/// Updates with at least this many bytes of pixels wait until the terminal has processed
/// the one before. Smaller ones don't, as a slow connection takes long to answer.
const LARGE_UPDATE: usize = 1 << 20;
/// The program that runs scripts, and the variable that names another one. It is installed
/// next to `bkpr`. Without it, widgets can't run.
const HOST: (&str, &str) = ("bkpr-widget-host", "BKPR_WIDGET_HOST");
/// The same for the program that draws on the GPU. Without it, the CPU draws everything.
const GPU: (&str, &str) = ("bkpr-widget-gpu", "BKPR_WIDGET_GPU");
const PIXELS: PixelBudget = PixelBudget {
    cpu: 400 << 20,
    gpu: 1200 << 20,
};
static LIMITS: Limits = Limits::new(MAX_RUNNING, 2, PIXELS);

/// `bkpr_widget_client::Area` in cells of the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    /// Width the script lays out for, in pixels.
    width: u32,
    /// Largest surface, in whole cells.
    limit: Size,
    /// Fill the limit instead of only shrinking to fit it.
    enlarge: bool,
}

impl Area {
    /// The same place in pixels.
    fn pixels(self) -> bkpr_widget_client::Area {
        let (cell_width, cell_height) = (self.limit.cell_width, self.limit.cell_height);
        bkpr_widget_client::Area {
            width: self.width,
            // Nothing fits in a limit that can't be measured.
            limit: self.limit.pixel_extent().unwrap_or((0, 0)),
            cell: (cell_width, cell_height),
            // One layout point per 1/18 of a row keeps text near the terminal's size.
            base: (f64::from(cell_height) / 18.0).clamp(0.25, SCALES.1),
            measure: f64::from(self.limit.rows) * 18.0,
            enlarge: self.enlarge,
        }
    }
}

/// Changed tiles of one widget, on their way to the terminal.
struct Tiles {
    /// A new view to apply the pixels to, after a size change.
    fit: Option<Fit>,
    pixels: PixelUpdate,
    /// Whether the terminal needs a moment for it.
    large: bool,
}

/// Cuts a widget's surface into the terminal's tiles.
#[derive(Default)]
struct Tiler {
    damage: Option<TileDamage>,
    /// Fit of a surface that has no tiles yet.
    fresh: Option<Fit>,
}

impl Encoder for Tiler {
    type Output = Tiles;

    fn resize(&mut self, area: bkpr_widget_client::Area, surface: Surface) -> Result<()> {
        let fit = fit(area.cell, surface).context("widget size")?;
        let mut damage = TileDamage::new(fit);
        damage.set_fixed(true);
        self.damage = Some(damage);
        self.fresh = Some(fit);
        Ok(())
    }

    fn changed(&mut self, [x0, y0, x1, y1]: [u32; 4]) {
        if let Some(damage) = &mut self.damage {
            damage.damage(x0..x1, y0..y1);
        }
    }

    fn encode(&mut self, pixels: &[u8]) -> Result<Option<Encoded<Tiles>>> {
        let damage = self.damage.as_mut().context("widget size")?;
        let fit = self.fresh.take();
        let generation = crate::graphical_view::next_generation()?;
        let tiles = damage.rasterize(pixels, PixelFormat::Rgba, generation)?;
        Ok(tiles.map(|pixels| {
            let bytes = pixels.tile_bytes();
            Encoded {
                output: Tiles {
                    fit,
                    pixels,
                    large: bytes >= LARGE_UPDATE,
                },
                bytes,
            }
        }))
    }
}

/// The surface in the fewest whole cells that hold it.
///
/// Never `None` for a surface of `Area`: both sides are at most `MAX_SIDE` in whole cells,
/// which is no more than the tiles and bytes that `Fit` accepts.
fn fit((cell_width, cell_height): (u32, u32), surface: Surface) -> Option<Fit> {
    let cells = Size {
        cols: surface.pixels.0.div_ceil(cell_width) as u16,
        rows: surface.pixels.1.div_ceil(cell_height) as u16,
        cell_width,
        cell_height,
    };
    Fit::new(surface.pixels, cells)
}

/// Read one posted script with current channel access, checking it is the posted file.
fn fetch(
    transfer: TransferClient<'_>,
    channel: &ChannelId,
    posted: &AttachmentDescriptor,
    cancel: &CancellationToken,
) -> Result<String> {
    let (found, bytes) = transfer
        .read_file_bytes(channel, &posted.id, MAX_SOURCE_BYTES as usize, cancel)?
        .context("the script is too large")?;
    source(posted, &found, bytes)
}

/// Whether a history of `height` rows can show any widget below its control line.
pub(super) fn has_room(height: u16) -> bool {
    height > MIN_ROWS
}

/// Find a program next to this one, or where its variable says.
fn program((name, variable): (&str, &str)) -> Option<PathBuf> {
    let path = match std::env::var_os(variable) {
        Some(path) => path.into(),
        None => std::env::current_exe()
            .ok()?
            .canonicalize()
            .ok()?
            .with_file_name(name),
    };
    path.is_file().then_some(path)
}

/// The client's job that looks for the programs.
pub(super) const PROBE: &str = "widgets:probe";
/// A session's job that tells its daemon whether this client shows widgets.
pub(super) const REPORT: &str = "widgets:report";

/// The widget programs that can run on this computer. Each start checks them again.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Programs {
    host: PathBuf,
    /// Draws on the GPU, if one is set up.
    gpu: Option<PathBuf>,
}

/// What this client knows about its widget programs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Support {
    /// Nobody has looked yet.
    #[default]
    Unknown,
    /// An explicit setting disabled widgets.
    Off,
    /// Something needed is missing.
    Missing,
    Ready(Arc<Programs>),
}

impl Support {
    fn available(&self, graphics: bool) -> bool {
        graphics && matches!(self, Self::Ready(_))
    }
}

fn probe_support(
    linux: bool,
    value: Option<&OsStr>,
    programs: impl FnOnce() -> Option<Programs>,
) -> Support {
    if !linux {
        return Support::Missing;
    }
    if value.is_some_and(|value| value != "1") {
        return Support::Off;
    }
    match programs() {
        Some(programs) => Support::Ready(Arc::new(programs)),
        None => Support::Missing,
    }
}

/// Look for a host program that `trusted` accepts and a kernel with the filter it locks
/// itself into. It opens files, so keep it off the interface's thread.
pub(super) fn probe() -> Support {
    probe_support(
        cfg!(target_os = "linux"),
        std::env::var_os("BKPR_WIDGETS").as_deref(),
        || {
            let find = |name| program(name).filter(|path| trusted(path).is_ok());
            let host = find(HOST).filter(|_| kernel_filters())?;
            Some(Programs {
                host,
                gpu: find(GPU),
            })
        },
    )
}

/// As if `probe` had found only this host.
#[cfg(test)]
pub(super) fn ready(host: impl Into<PathBuf>) -> Support {
    Support::Ready(Arc::new(Programs {
        host: host.into(),
        gpu: None,
    }))
}

#[cfg(target_os = "linux")]
fn kernel_filters() -> bool {
    let kill = libc::SECCOMP_RET_KILL_PROCESS;
    // SAFETY: the first call only reads `kill`, and the second closes an empty range.
    unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_ACTION_AVAIL,
            0,
            &raw const kill,
        ) == 0
            && libc::syscall(libc::SYS_close_range, u32::MAX, u32::MAX, 0) == 0
    }
}

#[cfg(not(target_os = "linux"))]
fn kernel_filters() -> bool {
    false
}

impl App {
    /// Offer Run if widgets can run here, and tell the session's agents.
    ///
    /// Run doesn't wait for the daemon. The report comes after the attachment is active and
    /// is sent again only if the answer changes. One that fails isn't repeated: agents then
    /// don't hear of widgets, which still run.
    pub(super) fn offer_widgets(&mut self, graphics: bool, support: &Support) {
        self.chat.offer_widgets(support);
        let widgets = support.available(graphics);
        if widgets == self.widgets_reported || self.jobs.is_full() || self.jobs.contains(REPORT) {
            return;
        }
        let endpoint = self.socket.clone();
        let sent = self.jobs.submit(REPORT.into(), move || {
            let _ = endpoint.checked(Operation::ClientActivate {
                detach_others: false,
                agent_socket: None,
                widgets,
            });
            Ok(Background::WidgetReport)
        });
        if sent.is_ok() {
            self.widgets_reported = widgets;
        }
    }
}

/// The program that draws on the GPU, with a private directory for its driver's cache.
fn gpu_program(path: &Path) -> Result<Program> {
    let mut program = trusted(path)?;
    if let Some(cache) = cache_root().map(|path| path.join("widget-gpu")) {
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache);
        // It only starts slower without one.
        if made.is_ok() {
            program.arg(cache);
        }
    }
    Ok(program)
}

/// One reference to a widget: the post and the position among its image references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) sequence: u64,
    pub(super) image: usize,
}

#[derive(Clone, Copy)]
struct Displayed {
    /// The number of its area, and its tiles.
    target: (u64, Fit),
    origin: (i32, i32),
    enlarged: bool,
}

/// One started reference, until its channel is left or it runs again.
struct Item {
    key: Key,
    surface: &'static str,
    /// Gone after a failure.
    worker: Option<Worker<Tiles>>,
    failure: Option<String>,
    view: Option<View>,
    view_revision: u64,
    frame: Frame,
    area: Option<Area>,
    /// Number of the current area; only frames drawn for it are shown.
    revision: u64,
    /// Rows its content takes in the chat, once known.
    rows: Option<u16>,
    /// Signed cell origin in `frame`, while it may draw.
    origin: Option<(i32, i32)>,
    /// The renderer omitted this mount on its last submission.
    denied: bool,
    /// The host was told to draw, not to pause.
    shown: bool,
    /// The placement last submitted to the terminal, not the next one to draw.
    displayed: Option<Displayed>,
    /// A press was sent and its release wasn't.
    pressed: bool,
    /// Card pixel last reported under the pointer.
    hovered: Option<(i32, i32)>,
}

/// A cell inside one widget's frame.
pub(super) type Point = (Key, (u16, u16));

/// The widgets started in this chat view.
#[derive(Default)]
pub(super) struct InlineWidgets {
    /// The attachment to fetch scripts from.
    endpoint: Option<Endpoint>,
    support: Support,
    channel: Option<ChannelId>,
    items: Vec<Item>,
    /// Changes whenever a reference may need another number of rows.
    revision: u64,
    /// The widget filling the screen, and the cells it has there.
    maximized: Option<(Key, Size)>,
    /// An opaque image viewer covers the whole chat.
    covered: bool,
    /// A large update was applied since `take_large`.
    large: bool,
    /// The theme the widgets start from, by its revision, and its colors.
    theme: (u64, Option<Arc<str>>),
}

fn encode_theme(theme: &Theme) -> Option<Arc<str>> {
    use std::fmt::Write as _;

    let colors = widget_colors(theme)?;
    let mut encoded = String::with_capacity(colors.len() * 6);
    for [r, g, b] in colors {
        write!(encoded, "{r:02x}{g:02x}{b:02x}").expect("writing to a String");
    }
    Some(encoded.into())
}

impl InlineWidgets {
    /// Fetch scripts through this attachment. Nothing is offered before `set_support`.
    pub(super) fn new(endpoint: &Endpoint) -> Self {
        Self {
            endpoint: Some(endpoint.clone()),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn with_host(host: PathBuf, endpoint: Endpoint) -> Self {
        Self {
            endpoint: Some(endpoint),
            support: ready(host),
            ..Self::default()
        }
    }

    /// Take what `probe` found. Returns whether that is news.
    pub(super) fn set_support(&mut self, support: &Support) -> bool {
        let changed = self.support != *support;
        if changed {
            self.support = support.clone();
        }
        changed
    }

    /// Start a paint: nothing is on screen until `place` says so.
    pub(super) fn begin(&mut self) {
        self.items.iter_mut().for_each(|item| item.origin = None);
    }

    /// Use the theme the chat is painted with, from the next `commit` on.
    pub(super) fn set_theme(&mut self, theme: &Theme) {
        if self.theme.0 != theme.revision() {
            self.theme = (theme.revision(), encode_theme(theme));
        }
    }

    /// Follow the painted channel, ending the previous channel's widgets.
    pub(super) fn select(&mut self, channel: &ChannelId) {
        if self.channel.as_ref().is_some_and(|own| own != channel) {
            self.retire_all();
        }
    }

    /// Run one reference's script. Call only for the user's own press of Run.
    pub(super) fn start(&mut self, key: Key, channel: &ChannelId, file: &AttachmentDescriptor) {
        self.select(channel);
        self.retire(key);
        let (Support::Ready(programs), Some(endpoint), true) =
            (self.support.clone(), self.endpoint.clone(), runnable(file))
        else {
            return;
        };
        self.channel = Some(channel.clone());
        if self.items.len() >= MAX_RUNNING
            && let Some(failed) = self.items.iter().position(|item| item.worker.is_none())
        {
            // Only its message is lost.
            self.items.remove(failed);
        }
        let used = |id: &&&str| !self.items.iter().any(|item| item.surface == **id);
        let Some(surface) = SURFACES.iter().find(used) else {
            return;
        };
        let (channel, file) = (channel.clone(), file.clone());
        let prepare = move |cancel: &CancellationToken| {
            // First, so nothing is downloaded for a host that can't run it.
            let host = trusted(&programs.host)?;
            Ok(Script {
                source: fetch(TransferClient::User(&endpoint), &channel, &file, cancel)?,
                host,
                // Optional: without it, the CPU draws.
                gpu: programs
                    .gpu
                    .as_deref()
                    .and_then(|path| gpu_program(path).ok()),
            })
        };
        let (worker, failure) = match Worker::start(&LIMITS, Tiler::default(), prepare) {
            Ok(worker) => (Some(worker), None),
            Err(error) => (None, Some(safe_text(&format!("{error:#}")))),
        };
        self.items.push(Item::new(key, surface, worker, failure));
        self.revision += 1;
    }

    /// Whether a large update was applied since the last call.
    pub(super) fn take_large(&mut self) -> bool {
        std::mem::take(&mut self.large)
    }

    fn item(&self, key: Key) -> Option<&Item> {
        self.items.iter().find(|item| item.key == key)
    }

    fn item_mut(&mut self, key: Key) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.key == key)
    }

    pub(super) fn running(&self, key: Key) -> bool {
        self.item(key).is_some_and(|item| item.worker.is_some())
    }

    /// See the field.
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Rows a reference takes below its control line. Nothing is reserved for a widget
    /// that hasn't drawn yet, or when a history of `height` rows is too small for any.
    pub(super) fn rows(&self, key: Key, height: u16) -> u16 {
        self.item(key)
            .filter(|item| item.worker.is_some() && has_room(height))
            .and_then(|item| item.rows)
            .unwrap_or(0)
    }

    /// Whether to offer Run, or Stop for a widget that already runs whatever its slot.
    pub(super) fn controllable(
        &self,
        key: Key,
        file: &AttachmentDescriptor,
        graphics: bool,
        limit: u16,
    ) -> bool {
        self.running(key)
            || self.support.available(graphics)
                && limit >= MIN_ROWS
                && runnable(file)
                && self.has_room()
    }

    /// Running references that need a Stop control when visible.
    pub(super) fn running_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.worker.is_some())
            .count()
    }

    fn has_room(&self) -> bool {
        self.running_count() < MAX_RUNNING
    }

    /// Whether a change in viewer coverage requires laying out the chat again.
    pub(super) fn set_covered(&mut self, covered: bool) -> bool {
        std::mem::replace(&mut self.covered, covered) != covered && !self.items.is_empty()
    }

    /// Whether to offer filling the screen.
    pub(super) fn enlargeable(&self, key: Key) -> bool {
        self.item(key).is_some_and(|item| item.view.is_some()) && self.maximized.is_none()
    }

    /// What to say next to the name, or `None` while the widget draws.
    pub(super) fn note(
        &self,
        key: Key,
        file: &AttachmentDescriptor,
        graphics: bool,
        limit: u16,
    ) -> Option<String> {
        let running = self.running(key);
        let state = if running { "Paused" } else { "Widget" };
        let item = self.item(key);
        Some(
            if let Some(failure) = item.and_then(|item| item.failure.as_ref()) {
                format!("Widget stopped: {failure}")
            } else if !graphics {
                format!("{state}: needs Kitty graphics")
            } else if !runnable(file) {
                "Widget: too large to run, or empty".into()
            } else if !running && self.support == Support::Unknown {
                "Widget".into()
            } else if !running && self.support == Support::Off {
                "Widget off (set BKPR_WIDGETS=1)".into()
            } else if !running && self.support == Support::Missing {
                "Widget: can't run on this computer".into()
            } else if limit < MIN_ROWS {
                format!("{state}: needs more room")
            } else if !running && !self.has_room() {
                format!("Widget: stop one first, {MAX_RUNNING} are open")
            } else if self.maximized.is_some_and(|(own, _)| own == key) {
                "Filling the screen".into()
            } else if item.is_some_and(|item| item.rows.is_none()) {
                "Starting…".into()
            } else if running {
                return None;
            } else {
                IDLE.into()
            },
        )
    }

    /// Put a running widget at an origin local to `area`, below its control line, with at
    /// most `limit` rows. Returns its visible part, if there is any.
    pub(super) fn place(
        &mut self,
        key: Key,
        origin: (i32, i32),
        (columns, limit): (u16, u16),
        area: Rect,
        history: Size,
    ) -> Option<Rect> {
        if self.covered || self.maximized.is_some() || limit < MIN_ROWS || columns == 0 {
            return None;
        }
        let item = self.item_mut(key)?;
        item.worker.as_ref()?;
        let limit = Size {
            cols: columns.clamp(1, MAX_COLUMNS),
            rows: limit.min(MAX_ROWS),
            ..history
        };
        // An unmeasured widget counts as its control line and one row, so it starts even when
        // Run is on the last line.
        let (top, rows) = item.rows.map_or((origin.1 - 1, 2), |rows| (origin.1, rows));
        let shown = visible((origin.0, top), (limit.cols, rows), area)?;
        item.set_area(Area {
            width: u32::from(limit.cols) * limit.cell_width,
            limit,
            enlarge: false,
        });
        item.origin = Some(origin);
        item.frame.size = history;
        item.rows?;
        let columns = item
            .view
            .as_ref()
            .map_or(limit.cols, |view| view.fit().viewport().cols);
        if columns == limit.cols {
            Some(shown)
        } else {
            visible(origin, (columns, rows), area)
        }
    }

    /// Finish a paint, pausing the hosts of cards that are off screen.
    pub(super) fn commit(&mut self) {
        if let Some((key, size)) = self.maximized
            && let Some(item) = self.item_mut(key)
            && let Some(area) = item.area
        {
            item.set_area(Area {
                limit: size,
                enlarge: true,
                ..area
            });
            item.frame.size = size;
            item.center();
        }
        for item in &mut self.items {
            item.remount();
        }
        self.sync_visibility();
    }

    fn sync_visibility(&mut self) {
        let shown = |item: &&Item| item.worker.is_some() && item.origin.is_some() && !item.denied;
        let sharing = self.items.iter().filter(shown).count() as u32;
        for item in &mut self.items {
            item.commit(sharing, &self.theme.1);
        }
    }

    /// Let a drawn widget fill the screen, once `resize_maximized` says how large that is.
    /// Returns whether it may.
    pub(super) fn maximize(&mut self, key: Key) -> bool {
        let Some(item) = self.item(key).filter(|_| self.enlargeable(key)) else {
            return false;
        };
        self.maximized = Some((key, item.frame.size));
        self.revision += 1;
        true
    }

    /// Follow the cells available on the screen. Returns whether that changes anything.
    pub(super) fn resize_maximized(&mut self, size: Size) -> bool {
        match &mut self.maximized {
            Some((_, own)) if *own != size => {
                *own = size;
                true
            }
            _ => false,
        }
    }

    /// Put the maximized widget back in the chat.
    pub(super) fn restore(&mut self) {
        if let Some((key, _)) = self.maximized.take() {
            if let Some(item) = self.item_mut(key) {
                item.release(None);
                item.pointer(None);
                if item.area.is_some_and(|area| area.enlarge) {
                    item.view = None;
                }
            }
            self.revision += 1;
        }
    }

    pub(super) fn maximized(&self) -> Option<Key> {
        self.maximized.map(|(key, _)| key)
    }

    /// End one widget and forget its state.
    pub(super) fn retire(&mut self, key: Key) {
        if self.maximized() == Some(key) {
            self.restore();
        }
        self.items.retain(|item| item.key != key);
        self.revision += 1;
    }

    /// End every widget.
    pub(super) fn retire_all(&mut self) {
        self.large = false;
        self.channel = None;
        if !self.items.is_empty() {
            self.items.clear();
            self.maximized = None;
            self.revision += 1;
        }
    }

    /// Offer visible mounts for admission, including paused mounts awaiting capacity.
    pub(super) fn surfaces(
        &self,
        body: Rect,
        theme: &Theme,
        host: &bkpr_tui_framework::ColorProbe,
    ) -> impl Iterator<Item = bkpr_tui_framework::Surface<'_>> {
        let paper = match theme.background(bkpr_tui_framework::Role::Base, false) {
            bkpr_protocol::ColorSource::Rgb(rgb) => Some(rgb),
            _ => host.background,
        };
        let ink = host.foreground;
        self.items.iter().filter_map(move |item| {
            let view = item.view.as_ref()?;
            let size = view.fit().viewport();
            let rect = visible(item.origin?, (size.cols, size.rows), body)?;
            view.mounted_surface(item.surface, rect, &item.frame, paper, ink)
        })
    }

    pub(super) fn wake_fds(&self) -> impl Iterator<Item = RawFd> {
        self.items
            .iter()
            .filter_map(|item| Some(item.worker.as_ref()?.wake_fd()))
    }

    /// Apply available frames, leaving large updates queued behind a terminal fence.
    pub(super) fn poll_with_fence(
        &mut self,
        transports: &mut Vec<PreparedTransport>,
        fenced: bool,
    ) -> bool {
        let large = self.maximized();
        let mut repaint = false;
        for item in &mut self.items {
            repaint |= item.poll(fenced, transports, &mut self.large);
        }
        if large.is_some_and(|key| !self.running(key)) {
            self.restore();
        }
        if repaint {
            self.revision += 1;
        }
        repaint
    }

    /// Record widget surfaces included in a successful terminal submission.
    pub(super) fn submitted(&mut self, surfaces: &[&str]) {
        let mut changed = false;
        for item in &mut self.items {
            let admitted = surfaces.contains(&item.surface);
            let denied = !admitted && !item.frame.placements.is_empty();
            changed |= std::mem::replace(&mut item.denied, denied) != denied;
            item.submit(admitted.then(|| item.placement()).flatten());
        }
        if changed {
            self.sync_visibility();
        }
    }

    /// Follow the pointer over a submitted card, including after layout moves it.
    pub(super) fn pointer(&mut self, at: Option<Point>) {
        let maximized = self.maximized();
        for item in &mut self.items {
            item.pointer(item.event_cell(at, maximized));
        }
    }

    /// `pointer` as the chat sees it, which says nothing about a maximized widget.
    pub(super) fn chat_pointer(&mut self, at: Option<Point>) {
        if self.maximized.is_none() {
            self.pointer(at);
        }
    }

    /// `release` as the chat sees it, which says nothing about a maximized widget.
    pub(super) fn chat_release(&mut self, at: Option<Point>) {
        if self.maximized.is_none() {
            self.release(at);
        }
    }

    /// Press a card, unless too much input is already waiting.
    pub(super) fn press(&mut self, at: Point) {
        let maximized = self.maximized();
        if let Some(item) = self.item_mut(at.0)
            && let Some(cell) = item.event_cell(Some(at), maximized)
        {
            item.press(cell);
        }
    }

    /// End a press; a release off the pressed card cancels it.
    pub(super) fn release(&mut self, at: Option<Point>) {
        let maximized = self.maximized();
        for item in &mut self.items {
            item.release(item.event_cell(at, maximized));
        }
    }
}

impl Item {
    fn new(
        key: Key,
        surface: &'static str,
        worker: Option<Worker<Tiles>>,
        failure: Option<String>,
    ) -> Self {
        Self {
            key,
            surface,
            worker,
            failure,
            view: None,
            view_revision: 0,
            frame: graphics_frame(Size {
                cols: 1,
                rows: 1,
                cell_width: 1,
                cell_height: 1,
            }),
            area: None,
            revision: 0,
            rows: None,
            origin: None,
            denied: false,
            shown: false,
            displayed: None,
            pressed: false,
            hovered: None,
        }
    }

    fn set_area(&mut self, area: Area) {
        let Some(old) = self.area.replace(area).filter(|old| *old != area) else {
            self.revision = self.revision.max(1);
            return;
        };
        self.revision += 1;
        let cells = |area: Area| (area.limit.cell_width, area.limit.cell_height, area.enlarge);
        if cells(old) != cells(area) {
            // Old tiles don't line up any more. Otherwise they stay until new ones come.
            self.view = None;
        }
    }

    /// Center the tiles in the whole frame.
    fn center(&mut self) {
        let view = self.view.as_ref().map(|view| view.fit().viewport());
        let (cols, rows) = view.map_or((0, 0), |view| (view.cols, view.rows));
        let middle = |whole: u16, part: u16| i32::from(whole.saturating_sub(part) / 2);
        self.origin = Some((
            middle(self.frame.size.cols, cols),
            middle(self.frame.size.rows, rows),
        ));
    }

    fn commit(&mut self, sharing: u32, colors: &Option<Arc<str>>) {
        let shown = self.origin.is_some() && !self.denied;
        if std::mem::replace(&mut self.shown, shown) && !shown {
            // A press can't finish out of sight.
            self.release(None);
            self.pointer(None);
        }
        if let Some(worker) = &self.worker {
            worker.present(Presentation {
                area: self.area.map(|area| (self.revision, area.pixels())),
                visible: shown,
                sharing,
                colors: colors.as_ref(),
            });
        }
    }

    fn remount(&mut self) {
        self.frame.images.clear();
        self.frame.placements.clear();
        if let (Some(origin), Some(view)) = (self.origin, &self.view) {
            view.mount(&mut self.frame, (origin.0.min(0), origin.1.min(0)));
        }
        if self.frame.placements.is_empty() {
            self.denied = false;
        }
    }

    fn poll(
        &mut self,
        fenced: bool,
        transports: &mut Vec<PreparedTransport>,
        large: &mut bool,
    ) -> bool {
        let Some(worker) = &mut self.worker else {
            return false;
        };
        let revision = self.revision;
        let hold =
            |update: &Update<Tiles>| fenced && update.output.large && update.revision == revision;
        let Some(ready) = worker.take(hold) else {
            return false;
        };
        match ready {
            Err(error) => {
                self.failure = Some(safe_text(&format!("{error:#}")));
                self.worker = None;
                self.view = None;
                self.pressed = false;
                self.remount();
                true
            }
            Ok(Update { revision, output }) => {
                if revision != self.revision {
                    return false;
                }
                let mut repaint = false;
                if let Some(fit) = output.fit {
                    let maximized = self.area.is_some_and(|area| area.enlarge);
                    let rows = Some(fit.viewport().rows);
                    self.view_revision = revision;
                    repaint = self.view.as_ref().is_none_or(|view| {
                        !maximized
                            && (self.rows != rows
                                || view.fit().viewport().cols != fit.viewport().cols)
                    });
                    self.view = Some(View::new(fit));
                    if maximized {
                        self.center();
                    } else {
                        self.rows = rows;
                    }
                }
                if let Some(view) = &mut self.view {
                    view.apply(output.pixels, transports);
                    *large |= output.large;
                    self.remount();
                }
                repaint
            }
        }
    }

    fn placement(&self) -> Option<Displayed> {
        Some(Displayed {
            target: (self.view_revision, self.view.as_ref()?.fit()),
            origin: self.origin?,
            enlarged: self.area?.enlarge,
        })
    }

    fn submit(&mut self, displayed: Option<Displayed>) {
        let target = |placement: Displayed| (placement.target, placement.enlarged);
        if self.displayed.map(target) != displayed.map(target) {
            self.release(None);
            self.pointer(None);
        }
        self.displayed = displayed;
    }

    fn event_cell(&self, at: Option<Point>, maximized: Option<Key>) -> Option<(u16, u16)> {
        let (key, cell) = at?;
        let displayed = self.displayed?;
        let active = match maximized {
            Some(key) => key == self.key && displayed.enlarged,
            None => !displayed.enlarged,
        };
        (key == self.key && active).then_some(cell)
    }

    fn pointer(&mut self, cell: Option<(u16, u16)>) {
        let at = cell.and_then(|cell| self.pixel(cell));
        if at == self.hovered {
            return;
        }
        let sent = match at {
            Some((x, y)) => self.send(Input::Move(x, y)),
            None => self.send(Input::Leave),
        };
        if sent {
            self.hovered = at;
        }
    }

    fn press(&mut self, cell: (u16, u16)) {
        if let Some((x, y)) = self.pixel(cell)
            && !self.pressed
        {
            self.pressed = self.send(Input::Down(x, y));
        }
    }

    fn release(&mut self, cell: Option<(u16, u16)>) {
        if std::mem::take(&mut self.pressed) {
            let (x, y) = cell.and_then(|cell| self.pixel(cell)).unwrap_or(OUTSIDE);
            self.send(Input::Up(x, y));
        }
    }

    fn pixel(&self, (x, y): (u16, u16)) -> Option<(i32, i32)> {
        let Displayed {
            target: (_, fit),
            origin,
            ..
        } = self.displayed?;
        let col = u16::try_from(i32::from(x) - origin.0).ok()?;
        let row = u16::try_from(i32::from(y) - origin.1).ok()?;
        let (x, y) = fit.source_cell(col, row)?;
        Some((x as i32, y as i32))
    }

    /// Queue an input for the surface on screen. Refuses it without one, or as `Worker::send`.
    fn send(&self, input: Input) -> bool {
        let (Some(worker), Some(displayed)) = (&self.worker, self.displayed) else {
            return false;
        };
        let (revision, fit) = displayed.target;
        worker.send((revision, fit.source()), input)
    }
}

/// Visible part of a card in screen cells, if any.
fn visible(origin: (i32, i32), (columns, rows): (u16, u16), history: Rect) -> Option<Rect> {
    let left = origin.0.max(0);
    let right = (origin.0 + i32::from(columns)).min(i32::from(history.width));
    let top = origin.1.max(0);
    let bottom = (origin.1 + i32::from(rows)).min(i32::from(history.height));
    (left < right && top < bottom).then(|| Rect {
        x: history.x + left as u16,
        y: history.y + top as u16,
        width: (right - left) as u16,
        height: (bottom - top) as u16,
    })
}

#[cfg(test)]
// `bkpr-widget-client` checks the limits in it.
#[allow(dead_code)]
#[path = "../../../experiments/psychoscript-widget/src/wire.rs"]
mod host_wire;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_files::WIDGET_MIME;
    use bkpr_protocol::channels::AttachmentMediaType;
    use bkpr_widget_client::{MAX_SIDE, State};
    use std::{
        os::unix::net::UnixStream,
        time::{Duration, Instant},
    };

    #[test]
    fn widget_defaults_and_overrides_respect_platform_and_support() {
        use std::os::unix::ffi::OsStrExt;

        for (value, enabled) in [
            (None, true),
            (Some(b"1".as_slice()), true),
            (Some(b"0".as_slice()), false),
            (Some(b"".as_slice()), false),
            (Some(b"true".as_slice()), false),
            (Some(b"01".as_slice()), false),
            (Some(b"1 ".as_slice()), false),
            (Some(b"1\xff".as_slice()), false),
        ] {
            let value = value.map(OsStr::from_bytes);
            let skip = || panic!("disabled widgets shouldn't probe programs");
            assert_eq!(probe_support(false, value, skip), Support::Missing);

            if enabled {
                let found = || {
                    Some(Programs {
                        host: "/widget-host".into(),
                        gpu: None,
                    })
                };
                assert!(probe_support(true, value, found).available(true));
                assert_eq!(probe_support(true, value, || None), Support::Missing);
            } else {
                assert_eq!(probe_support(true, value, skip), Support::Off);
            }
        }
    }

    #[test]
    fn widget_fetch_accepts_only_the_verified_posted_file() {
        use bkpr_protocol::{
            Payload,
            channels::{AttachmentFile, AttachmentId, ChannelRequest, ChannelResponse},
        };
        use sha2::{Digest, Sha256};

        let directory = tempfile::tempdir().unwrap();
        let host_path = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("card.psychoscript");
        let source = b"ui.text('hello')";
        std::fs::write(&host_path, source).unwrap();
        let original = AttachmentDescriptor {
            id: AttachmentId("posted-card".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: source.len() as u32,
            file: Some(AttachmentFile {
                session_id: "session".into(),
                host_path,
                display_name: "card.psychoscript".into(),
                mime_type: WIDGET_MIME.into(),
                sha256: format!("{:x}", Sha256::digest(source)),
                download_only: false,
            }),
        };
        let channel = ChannelId("thread".into());
        let fetch_resolved = |posted: &AttachmentDescriptor, resolved: &AttachmentDescriptor| {
            let connect = |request| {
                let ChannelRequest::ResolveAttachment {
                    channel_id,
                    attachment_id,
                } = request
                else {
                    panic!("expected an authorized attachment resolution");
                };
                assert_eq!(channel_id, channel);
                assert_eq!(attachment_id, original.id);
                let (stream, _peer) = UnixStream::pair()?;
                Ok((
                    stream,
                    Payload::Channels(ChannelResponse::AttachmentResolved {
                        attachment: resolved.clone(),
                    }),
                ))
            };
            fetch(
                TransferClient::Relay { connect: &connect },
                &channel,
                posted,
                &CancellationToken::new(),
            )
        };

        assert_eq!(
            fetch_resolved(&original, &original).unwrap().as_bytes(),
            source
        );

        // A valid replacement resolves under the same ID and is internally
        // consistent. Its verified bytes still do not belong to this post.
        let mut replacement = original.clone();
        let found = replacement.file.as_mut().unwrap();
        let substituted = b"ui.text('other')";
        assert_eq!(substituted.len(), source.len());
        std::fs::write(&found.host_path, substituted).unwrap();
        found.sha256 = format!("{:x}", Sha256::digest(substituted));
        assert_eq!(
            fetch_resolved(&original, &replacement)
                .unwrap_err()
                .to_string(),
            "the script isn't the posted file"
        );
        assert_eq!(
            fetch_resolved(&original, &original)
                .unwrap_err()
                .to_string(),
            "attachment digest mismatch"
        );

        let mut wrong_size = replacement.clone();
        wrong_size.byte_len -= 1;
        assert_eq!(
            fetch_resolved(&wrong_size, &replacement)
                .unwrap_err()
                .to_string(),
            "the script isn't the posted file"
        );

        let mut disabled = replacement.clone();
        disabled.file.as_mut().unwrap().download_only = true;
        assert_eq!(
            fetch_resolved(&replacement, &disabled)
                .unwrap_err()
                .to_string(),
            "the script isn't the posted file"
        );
    }

    #[test]
    fn the_host_can_decode_each_client_palette_role() {
        use bkpr_protocol::ColorSource::Rgb;
        use bkpr_tui_framework::{ColorProbe, Role, ThemeStyles, default_style};

        let mut theme = Theme::default();
        theme.update(&ColorProbe::default(), 0, |_| {
            let base = std::array::from_fn(|index| {
                let n = index as u8;
                let mut style = default_style();
                style.foreground_source = Rgb([n, 0x4a, 0xfe]);
                style.background_source = Rgb([n, 0xbc, 0x21]);
                style
            });
            let selected = base.clone();
            let mut panel = base.clone();
            panel[Role::Base as usize].background_source = Rgb([0x12, 0x34, 0x56]);
            ThemeStyles {
                base,
                selected,
                panel,
            }
        });
        let packet = encode_theme(&theme).unwrap();
        let received: std::collections::BTreeMap<_, _> =
            host_wire::palette(&packet).unwrap().collect();
        let style_rgb = |role: Role, ink| {
            if ink {
                format!("{:02x}4afe", role as u8)
            } else {
                format!("{:02x}bc21", role as u8)
            }
        };
        assert_eq!(received.len(), 13);
        assert_eq!(received["card"], "123456");
        for (name, role, ink) in [
            ("bg", Role::Base, false),
            ("text", Role::Base, true),
            ("text-secondary", Role::Muted, true),
            ("separator", Role::Border, true),
            ("hover", Role::Hover, false),
            ("press", Role::Selected, false),
            ("accent", Role::Accent, true),
            ("success", Role::Success, true),
            ("warning", Role::Warning, true),
            ("error", Role::Error, true),
            ("accent-2", Role::Secondary, true),
            ("info", Role::Info, true),
        ] {
            assert_eq!(received[name], style_rgb(role, ink), "{name}");
        }
    }

    const HISTORY: Size = Size {
        cols: 80,
        rows: 20,
        cell_width: 10,
        cell_height: 20,
    };

    const KEY: Key = Key {
        sequence: 1,
        image: 0,
    };
    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 20,
    };

    fn with_worker(worker: Worker<Tiles>) -> InlineWidgets {
        InlineWidgets {
            items: vec![Item::new(KEY, SURFACES[0], Some(worker), None)],
            ..InlineWidgets::default()
        }
    }

    impl InlineWidgets {
        /// A running widget of `rows` rows whose host never answers.
        pub(in crate::app) fn unanswered(key: Key, rows: Option<u16>) -> Self {
            let mut widgets = with_worker(Worker::unanswered());
            widgets.items[0].key = key;
            widgets.items[0].rows = rows;
            widgets.revision = 1;
            widgets
        }

        fn worker(&self) -> &Worker<Tiles> {
            self.items[0].worker.as_ref().unwrap()
        }

        fn shared(&self) -> State {
            self.worker().state()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_downloaded_for_a_host_that_stopped_being_usable() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o444)).unwrap();
        let mut widgets = InlineWidgets::with_host(
            path,
            Endpoint::unmanaged(&directory.path().join("no daemon")),
        );
        let key = Key {
            sequence: 1,
            image: 0,
        };
        let file = serde_json::from_value(serde_json::json!({
            "id": "file", "media_type": "file", "byte_len": 1, "alt_text": null,
            "file": {"session_id": "session", "display_name": "card.psychoscript", "mime_type": WIDGET_MIME,
                "sha256": "0".repeat(64), "host_path": "/card", "download_only": false},
        }));
        widgets.start(key, &ChannelId("channel".into()), &file.unwrap());
        let end = Instant::now() + Duration::from_secs(5);
        while widgets.items[0].failure.is_none() {
            assert!(Instant::now() < end);
            widgets.poll_with_fence(&mut Vec::new(), false);
            std::thread::sleep(Duration::from_millis(1));
        }
        // Asking the missing daemon for the script would have failed first.
        assert_eq!(
            widgets.items[0].failure.as_deref(),
            Some("a widget program can't be run")
        );
    }

    fn paint(widgets: &mut InlineWidgets, origin: (i32, i32), columns: u16) -> Option<Rect> {
        widgets.begin();
        let shown = widgets.place(KEY, origin, (columns, 19), AREA, HISTORY);
        widgets.commit();
        submit_card(widgets);
        shown
    }

    fn submit_card(widgets: &mut InlineWidgets) {
        if !widgets.items[0].frame.placements.is_empty() {
            widgets.submitted(&[SURFACES[0]]);
        } else {
            widgets.submitted(&[]);
        }
    }

    fn draw_test_view(item: &mut Item, source: (u32, u32), cells: Size) {
        let fit = Fit::new(source, cells).unwrap();
        let mut damage = TileDamage::new(fit);
        damage.set_fixed(true);
        damage.damage(0..source.0, 0..source.1);
        let pixels = vec![0; (source.0 * source.1 * 4) as usize];
        let update = damage
            .rasterize(&pixels, PixelFormat::Rgba, 1)
            .unwrap()
            .unwrap();
        let mut view = View::new(fit);
        view.apply(update, &mut Vec::new());
        item.view = Some(view);
        item.view_revision = item.revision;
    }

    /// Shows an 11-row card of 40 columns.
    fn placed(origin: (i32, i32)) -> InlineWidgets {
        let mut widgets = InlineWidgets::unanswered(KEY, Some(11));
        let cells = Size {
            cols: 40,
            rows: 11,
            ..HISTORY
        };
        paint(&mut widgets, origin, 40);
        draw_test_view(&mut widgets.items[0], (400, 220), cells);
        assert!(paint(&mut widgets, origin, 40).is_some());
        widgets
    }

    fn inputs(widgets: &InlineWidgets) -> Vec<Input> {
        let inputs = widgets.worker().take_inputs();
        inputs.into_iter().map(|(_, input)| input).collect()
    }

    #[test]
    fn widget_mounts_keep_chat_paper_and_resume_after_graphics_pressure() {
        let host = bkpr_tui_framework::ColorProbe {
            truecolor: true,
            background: Some([10, 20, 30]),
            foreground: Some([210, 220, 230]),
            palette: (0..16).map(|i| (i, [25, 180, 190])).collect(),
            ..Default::default()
        };
        let mut theme = Theme::default();
        let paper = [34, 45, 56];
        crate::appearance::update_chat_theme(&mut theme, &host, Some(paper));
        let mut widgets = placed((2, -3));
        let mut other = placed((2, 9)).items.remove(0);
        other.surface = SURFACES[1];
        other.key.sequence += 1;
        widgets.items.push(other);
        widgets.commit();
        let retained = {
            let mounts: Vec<_> = widgets.surfaces(AREA, &theme, &host).collect();
            assert_eq!(mounts.len(), 2);
            for mount in &mounts {
                assert!(matches!(
                    mount.content,
                    bkpr_tui_framework::SurfaceContent::LivePixels(_)
                ));
                assert_eq!(mount.palette.unwrap().background, Some(paper));
            }
            assert_eq!(
                mounts[0].rect,
                Rect {
                    x: 2,
                    y: 0,
                    width: 40,
                    height: 8
                }
            );
            assert_eq!(mounts[0].frame.placements[0].row, -3);
            Arc::clone(&mounts[0].frame.images[0])
        };
        widgets.press((KEY, (3, 1)));
        widgets.submitted(&[SURFACES[1]]);
        assert!(!widgets.shared().visible);
        assert!(widgets.items[1].shown);
        assert!(
            matches!(inputs(&widgets).as_slice(), [Input::Down(..), Input::Up(x, y)] if (*x, *y) == OUTSIDE)
        );
        widgets.release(Some((KEY, (3, 1))));
        assert!(inputs(&widgets).is_empty());
        widgets.commit();
        assert!(!widgets.shared().visible);
        assert!(Arc::ptr_eq(
            &retained,
            &widgets
                .surfaces(AREA, &theme, &host)
                .next()
                .unwrap()
                .frame
                .images[0]
        ));
        widgets.submitted(&SURFACES[..2]);
        assert!(widgets.shared().visible);
        assert_eq!(widgets.shared().sharing, 2);
        assert!(widgets.maximize(KEY));
        widgets.resize_maximized(HISTORY);
        widgets.begin();
        widgets.commit();
        draw_test_view(
            &mut widgets.items[0],
            (400, 220),
            Size {
                cols: 40,
                rows: 11,
                ..HISTORY
            },
        );
        widgets.commit();
        let mount = widgets.surfaces(AREA, &theme, &host).next().unwrap();
        assert_eq!(
            mount.rect,
            Rect {
                x: 20,
                y: 4,
                width: 40,
                height: 11
            }
        );
        assert_eq!(mount.palette.unwrap().background, Some(paper));
        widgets.submitted(&[]);
        assert!(!widgets.shared().visible);
        widgets.submitted(&SURFACES[..1]);
        assert!(widgets.shared().visible);
    }

    #[test]
    fn widget_surface_fits_after_rounding_up_to_indivisible_cells() {
        let mut area = Area {
            width: 4096,
            limit: Size {
                cols: 500,
                rows: 250,
                cell_width: 13,
                cell_height: 19,
            },
            enlarge: true,
        };
        for height in [4096.0 * 18.0 / 19.0, 10000.0, 1.0] {
            let surface = area.pixels().surface(height).unwrap();
            let fit = fit(area.pixels().cell, surface).unwrap();
            let (width, height) = fit.viewport().pixel_extent().unwrap();
            assert!(width <= MAX_SIDE && height <= MAX_SIDE);
        }
        area.limit.cell_width = MAX_SIDE + 1;
        assert!(area.pixels().surface(100.0).is_none());
    }

    #[test]
    fn opaque_viewer_pauses_widgets_until_reveal_but_live_viewer_draws() {
        let mut widgets = placed((0, 0));
        assert!(widgets.set_covered(true));
        assert!(paint(&mut widgets, (0, 0), 40).is_none());
        assert!(!widgets.shared().visible);
        let counted = Instant::now();
        widgets.worker().count_from(counted);
        widgets.poll_with_fence(&mut Vec::new(), false);
        widgets.commit();
        assert_eq!(widgets.shared().counted, Some(counted));
        assert!(widgets.set_covered(false));
        assert!(paint(&mut widgets, (0, 0), 40).is_some());
        assert!(widgets.shared().visible);
        assert!(widgets.maximize(KEY));
        widgets.resize_maximized(HISTORY);
        paint(&mut widgets, (0, 0), 40);
        let shared = widgets.shared();
        assert!(shared.visible && shared.area.unwrap().1.enlarge);
    }

    /// The first tiles of an all white surface.
    fn tiles(area: Area, surface: Surface) -> Tiles {
        let (width, height) = surface.pixels;
        let mut tiler = Tiler::default();
        tiler.resize(area.pixels(), surface).unwrap();
        tiler.changed([0, 0, 1, 1]);
        let pixels = vec![255; width as usize * height as usize * 4];
        tiler.encode(&pixels).unwrap().unwrap().output
    }

    #[test]
    fn a_later_change_sends_only_its_tile_into_the_view_it_has() {
        let mut widgets = InlineWidgets::unanswered(KEY, None);
        paint(&mut widgets, (0, 0), 40);
        let area = widgets.items[0].area.unwrap();
        let surface = area.pixels().surface(90.0).unwrap();
        assert_eq!(surface.pixels, (400, 100), "four tiles of up to 128 pixels");
        let mut tiler = Tiler::default();
        tiler.resize(area.pixels(), surface).unwrap();
        let mut pixels = vec![0; 400 * 100 * 4];
        let first = tiler.encode(&pixels).unwrap().unwrap();
        assert!(first.output.fit.is_some());
        assert!(tiler.encode(&pixels).unwrap().is_none(), "nothing changed");
        let changed = (5 * 400 + 300) * 4;
        pixels[changed..changed + 4].fill(255);
        tiler.changed([300, 5, 301, 6]);
        let second = tiler.encode(&pixels).unwrap().unwrap();
        assert!(second.output.fit.is_none());
        assert_eq!((first.bytes, second.bytes), (pixels.len(), 128 * 100 * 4));
        let mut show = |output| {
            let update = Update {
                revision: 1,
                output,
            };
            widgets.worker().answer(Ok(update));
            widgets.poll_with_fence(&mut Vec::new(), false);
            widgets.items[0].frame.images.clone()
        };
        let (before, after) = (show(first.output), show(second.output));
        assert_eq!((before.len(), after.len()), (4, 4));
        let old = |image: &&Arc<_>| before.iter().any(|old| Arc::ptr_eq(old, image));
        assert_eq!(after.iter().filter(old).count(), 3);
    }

    #[test]
    fn input_names_the_surface_on_screen_in_its_own_pixels() {
        let mut widgets = InlineWidgets::unanswered(KEY, None);
        for (revision, columns) in [(1, 40), (2, 30)] {
            paint(&mut widgets, (0, 0), columns);
            let area = widgets.items[0].area.unwrap();
            let surface = area.pixels().surface(85.0).unwrap();
            assert_ne!(surface.pixels.1 % HISTORY.cell_height, 0);
            let output = tiles(area, surface);
            widgets.worker().answer(Ok(Update { revision, output }));
            widgets.poll_with_fence(&mut Vec::new(), false);
            paint(&mut widgets, (0, 0), columns);
            let at = (KEY, (1, 1));
            widgets.pointer(Some(at));
            widgets.press(at);
            widgets.release(Some(at));
            widgets.pointer(None);
            let (targets, sent): (Vec<_>, Vec<_>) =
                widgets.worker().take_inputs().into_iter().unzip();
            assert_eq!(targets, [(revision, surface.pixels); 4]);
            assert!(
                matches!(
                    sent[..],
                    [
                        Input::Move(..),
                        Input::Down(..),
                        Input::Up(..),
                        Input::Leave
                    ]
                ),
                "{sent:?}"
            );
        }
    }

    #[test]
    fn a_fence_holds_expanded_tiles_but_not_small_frames_or_errors() {
        let mut widgets = placed((0, 0));
        let mut queue = |side: u16| {
            let size = Size {
                cols: side,
                rows: side,
                cell_width: 1,
                cell_height: 1,
            };
            let source = (u32::from(side), u32::from(side));
            let area = Area {
                width: source.0,
                limit: size,
                enlarge: true,
            };
            let surface = Surface {
                pixels: source,
                scale: 1.0,
                width: f64::from(side),
            };
            let output = tiles(area, surface);
            let revision = widgets.items[0].revision;
            widgets.worker().answer(Ok(Update { revision, output }));
            widgets.poll_with_fence(&mut Vec::new(), true);
            widgets.worker().answered()
        };
        assert!(!queue(32));
        assert!(queue(512));
        assert!(!widgets.take_large());
        widgets.poll_with_fence(&mut Vec::new(), false);
        assert!(widgets.take_large());
        widgets.worker().answer(Err(anyhow::anyhow!("host quit")));
        assert!(widgets.poll_with_fence(&mut Vec::new(), true));
        assert_eq!(widgets.items[0].failure.as_deref(), Some("host quit"));
    }

    #[test]
    fn the_content_picks_the_rows_and_only_the_current_area_is_shown() {
        let mut widgets = InlineWidgets::unanswered(KEY, None);
        assert_eq!(paint(&mut widgets, (0, 0), 40), None);
        assert_eq!(widgets.rows(KEY, 20), 0, "nothing is reserved yet");
        let answer = |widgets: &mut InlineWidgets, revision| {
            let area = widgets.items[0].area.unwrap();
            let output = tiles(area, area.pixels().surface(90.0).unwrap());
            widgets.worker().answer(Ok(Update { revision, output }));
            widgets.poll_with_fence(&mut Vec::new(), false);
            let view = widgets.items[0].view.as_ref()?;
            Some(view.fit().viewport().cols)
        };
        assert_eq!(answer(&mut widgets, 1), Some(40));
        assert_eq!(widgets.rows(KEY, 20), 5, "90 points at 18 a row");
        paint(&mut widgets, (0, 0), 30);
        paint(&mut widgets, (0, 0), 40);
        widgets.items[0].view = None;
        assert_eq!(answer(&mut widgets, 1), None, "drawn for the first area");
        assert_eq!(answer(&mut widgets, 3), Some(40));
    }

    #[test]
    fn a_widget_follows_the_chats_theme_and_keeps_it_when_colors_are_unknown() {
        let themed = |foreground: [u8; 3], background: [u8; 3]| {
            let probe = bkpr_tui_framework::ColorProbe {
                truecolor: true,
                foreground: Some(foreground),
                background: Some(background),
                palette: (0..16).map(|index| (index, foreground)).collect(),
                ..Default::default()
            };
            let mut theme = Theme::default();
            crate::appearance::update_chat_theme(&mut theme, &probe, Some(background));
            theme
        };
        let mut widgets = InlineWidgets::unanswered(KEY, None);
        let mut show = |theme: &Theme| {
            widgets.set_theme(theme);
            paint(&mut widgets, (0, 0), 40);
            widgets.shared().colors.unwrap()
        };
        assert!(show(&themed([230; 3], [20; 3])).starts_with("141414"));
        let light = show(&themed([20; 3], [240; 3]));
        assert!(light.starts_with("f0f0f0") && light.len() == 13 * 6);
        // A terminal that stops telling its colors changes nothing.
        assert_eq!(show(&Theme::default()), light);
    }

    #[test]
    fn tall_content_shrinks_to_the_limit_and_a_maximized_card_grows_with_its_aspect() {
        let limit = Size {
            cols: 40,
            rows: 10,
            ..HISTORY
        };
        let mut area = Area {
            width: 400,
            limit,
            enlarge: false,
        };
        let cells = |surface| fit(area.pixels().cell, surface).unwrap().viewport();
        // One point is 20/18 pixels here, so 360 points are 400 pixels.
        let short = area.pixels().surface(90.0).unwrap();
        assert_eq!((short.pixels, cells(short).rows), ((400, 100), 5));
        let tall = area.pixels().surface(360.0).unwrap();
        assert_eq!((tall.pixels, cells(tall).cols), ((200, 200), 20));
        assert_eq!(tall.width, short.width, "the layout stays the same");
        area.enlarge = true;
        area.limit.cols = 200;
        area.limit.rows = 50;
        let large = area.pixels().surface(90.0).unwrap();
        assert_eq!(large.pixels, (2000, 500));
        for height in [0.0, 1e6] {
            let any = area.pixels().surface(height).unwrap();
            assert!(any.pixels.1 <= 1000 && any.scale >= SCALES.0);
        }
    }

    #[test]
    fn a_hidden_widget_leaves_its_share_to_the_visible_one() {
        let mut widgets = placed((0, 0));
        let other = Key {
            sequence: 2,
            image: 0,
        };
        let more = InlineWidgets::unanswered(other, Some(5)).items;
        widgets.items.extend(more);
        widgets.begin();
        widgets.place(KEY, (0, 0), (40, 19), AREA, HISTORY);
        widgets.place(other, (0, 12), (40, 19), AREA, HISTORY);
        widgets.commit();
        assert_eq!(widgets.shared().sharing, 2);
        paint(&mut widgets, (0, 0), 40);
        assert_eq!(widgets.shared().sharing, 1);
        assert!(widgets.items[1].origin.is_none());
    }

    #[test]
    fn a_failed_widget_leaves_the_others_running_and_gives_up_its_place() {
        let mut widgets = placed((0, 0));
        for sequence in 2..=MAX_RUNNING as u64 {
            let key = Key { sequence, image: 0 };
            let more = InlineWidgets::unanswered(key, Some(5)).items;
            widgets.items.extend(more);
        }
        assert!(!widgets.has_room());
        let worker = widgets.items[1].worker.as_ref().unwrap();
        worker.answer(Err(anyhow::anyhow!("broken")));
        assert!(widgets.poll_with_fence(&mut Vec::new(), false));
        assert_eq!(widgets.items[1].failure.as_deref(), Some("broken"));
        assert!(widgets.has_room());
        let running = widgets.items.iter().filter(|item| item.worker.is_some());
        assert_eq!(running.count(), MAX_RUNNING - 1);
        let wakes = |item: &Item| Some(item.worker.as_ref()?.wake_fd());
        let running: Vec<_> = widgets.items.iter().filter_map(wakes).collect();
        assert_eq!(widgets.wake_fds().collect::<Vec<_>>(), running);
    }

    #[test]
    fn a_maximized_card_takes_the_pointer_centered_and_returns() {
        let mut widgets = placed((0, 0));
        assert!(widgets.maximize(KEY));
        let screen = Size {
            cols: 100,
            rows: 31,
            ..HISTORY
        };
        assert!(widgets.resize_maximized(screen));
        assert_eq!(paint(&mut widgets, (0, 0), 40), None, "not in the chat");
        assert!(widgets.shared().area.unwrap().1.enlarge);
        let cells = Size {
            cols: 40,
            rows: 11,
            ..HISTORY
        };
        draw_test_view(&mut widgets.items[0], (400, 220), cells);
        widgets.commit();
        submit_card(&mut widgets);
        widgets.press((KEY, (30, 10)));
        // The chat cancels its own presses whenever the pointer is used elsewhere.
        widgets.chat_release(None);
        widgets.chat_pointer(None);
        assert_eq!(inputs(&widgets), [Input::Down(5, 10)]);
        widgets.restore();
        assert_eq!(inputs(&widgets)[0], Input::Up(OUTSIDE.0, OUTSIDE.1));
        assert!(paint(&mut widgets, (0, 0), 40).is_some());
        assert!(!widgets.shared().area.unwrap().1.enlarge);
    }

    #[test]
    fn escape_before_the_first_maximized_paint_keeps_the_inline_baseline() {
        let mut widgets = placed((0, 0));
        assert!(widgets.maximize(KEY));
        assert!(widgets.resize_maximized(Size {
            cols: 100,
            ..HISTORY
        }));
        widgets.restore();

        let shown = paint(&mut widgets, (0, 0), 40).unwrap();
        assert_eq!(shown.height, 11);
        assert!(widgets.items[0].displayed.is_some());
        widgets.press((KEY, (1, 1)));
        assert_eq!(inputs(&widgets), [Input::Down(15, 30)]);
    }

    #[test]
    fn unsubmitted_resize_keeps_the_displayed_fit_then_cancels_the_press() {
        let mut widgets = placed((0, 0));
        let next = Size {
            cols: 20,
            rows: 11,
            ..HISTORY
        };
        widgets.begin();
        let card = widgets
            .place(KEY, (2, 0), (next.cols, 19), AREA, HISTORY)
            .unwrap();
        assert_eq!(
            card.width, 40,
            "the previous tiles still fill the wider card"
        );
        draw_test_view(&mut widgets.items[0], (200, 220), next);
        widgets.commit();

        let at = (KEY, (3, 1));
        widgets.press(at);
        assert_eq!(inputs(&widgets), [Input::Down(35, 30)]);
        submit_card(&mut widgets);
        widgets.release(Some(at));
        widgets.pointer(Some(at));
        assert_eq!(
            inputs(&widgets),
            [Input::Up(OUTSIDE.0, OUTSIDE.1), Input::Move(15, 30)]
        );
    }

    #[test]
    fn a_card_with_no_visible_row_pauses_and_keeps_its_pending_release() {
        let mut widget = placed((0, 0));
        widget.press((KEY, (1, 1)));
        // Only the control line above the card is left on screen, then nothing.
        for origin in [(0, 20), (0, 20), (0, -11)] {
            assert_eq!(paint(&mut widget, origin, 40), None);
            assert!(!widget.shared().visible);
        }
        widget.release(Some((KEY, (1, 1))));
        let up = Input::Up(OUTSIDE.0, OUTSIDE.1);
        assert_eq!(inputs(&widget), [Input::Down(15, 30), up]);
    }

    #[test]
    fn a_widget_started_on_the_last_line_doesnt_wait_for_a_scroll() {
        let mut widget = placed((0, 0));
        widget.items[0].rows = None;
        for (origin, starts) in [
            ((0, 20), true),
            ((0, 21), false),
            ((0, 0), true),
            ((0, -1), false),
        ] {
            assert_eq!(paint(&mut widget, origin, 40), None);
            assert_eq!(widget.shared().visible, starts, "{origin:?}");
        }
    }

    #[test]
    fn hover_follows_a_card_that_moves_under_a_still_pointer() {
        let mut widget = placed((0, 0));
        widget.pointer(Some((KEY, (1, 5))));
        widget.pointer(Some((KEY, (1, 5))));
        assert_eq!(inputs(&widget), [Input::Move(15, 110)]);
        paint(&mut widget, (0, 2), 40);
        widget.pointer(Some((KEY, (1, 5))));
        assert_eq!(inputs(&widget), [Input::Move(15, 70)]);
    }

    #[test]
    fn pointer_cells_map_to_card_pixels_when_its_top_is_scrolled_off() {
        let mut widget = placed((5, -3));
        widget.pointer(Some((KEY, (5, 0))));
        assert_eq!(inputs(&widget), [Input::Move(5, 70)]);
        widget.pointer(Some((KEY, (4, 0))));
        assert_eq!(inputs(&widget), [Input::Leave]);
        let area = Rect { x: 2, y: 1, ..AREA };
        let shown = visible((5, -3), (40, 11), area).unwrap();
        assert_eq!((shown.x, shown.y, shown.height), (7, 1, 8));
    }

    #[test]
    fn an_input_flood_is_bounded_and_every_admitted_press_is_released() {
        let mut widget = placed((0, 0));
        for turn in 0..100 {
            widget.pointer(Some((KEY, (turn % 40, 0))));
            widget.press((KEY, (0, 0)));
            widget.release((turn % 2 == 0).then_some((KEY, (0, 0))));
            widget.pointer(None);
        }
        let sent = inputs(&widget);
        assert!(sent.len() <= 32);
        let mut held = false;
        for input in &sent {
            match input {
                Input::Down(..) => assert!(!std::mem::replace(&mut held, true)),
                Input::Up(..) => assert!(std::mem::take(&mut held)),
                _ => {}
            }
        }
        assert!(!held);
        assert_eq!(sent.last(), Some(&Input::Leave));
    }
}
