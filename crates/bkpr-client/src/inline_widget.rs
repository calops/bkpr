//! A PsychoScript attachment drawn in place of its reference in a post.
//!
//! Nothing is fetched or run until the user presses Run on that reference.
//! `bkpr-widget-host` then runs the script in its own sandboxed process and paints
//! pixels. A worker thread per widget asks it for each frame, so a hidden widget gets no
//! requests and uses no CPU. Run is offered only once `probe` found that it can work.

use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Frame, Operation, PixelFormat, Size,
    channels::{AttachmentDescriptor, AttachmentMediaType, ChannelId},
};
use bkpr_tui_framework::{
    PreparedTransport, Rect, graphics_frame,
    pixel_view::{Fit, PixelUpdate, TileDamage, View},
    safe_text,
};
use std::{
    collections::VecDeque,
    ffi::{CString, OsStr},
    fs::File,
    io::{BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::{CancellationToken, DropGuard};

use bkpr_tui_framework::Theme;

use super::{App, Background};
use crate::{
    appearance::widget_colors,
    attachment_desktop::cache_root,
    channel_files::{TransferClient, WIDGET_MIME},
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
/// Largest script fetched or run. The host refuses more.
const MAX_SOURCE_BYTES: u32 = 64 << 10;
/// References whose buttons are offered at once; each painted button needs its own slot.
pub(super) const CONTROLS: usize = 16;
const MAX_COLUMNS: u16 = 72;
/// Shortest time between two frames of one widget: leaves room above 60 a second.
const FRAME_INTERVAL: Duration = Duration::from_micros(8333);
/// Shortest time between two sizes a script picks, as each one moves the chat around it.
const RESIZE_INTERVAL: Duration = Duration::from_millis(100);
/// Pixel bytes a second that all visible widgets share equally.
const PIXEL_BUDGET: u64 = 400 << 20;
/// The same for widgets drawn on the GPU, whose pixels cost the CPU far less.
const GPU_PIXEL_BUDGET: u64 = 1200 << 20;
/// Updates with at least this many bytes of pixels wait until the terminal has processed
/// the one before. Smaller ones don't, as a slow connection takes long to answer.
const LARGE_UPDATE: usize = 1 << 20;
/// Pixels per layout point the host accepts, in millionths.
const SCALES: (f64, f64) = (0.02, 8.0);
/// Longest surface side the host accepts, in pixels.
const MAX_SIDE: u32 = 4096;
/// Longest wait for a frame before the host is killed. Rune's own script budget can't
/// interrupt a regular expression, layout or painting.
const REPLY_DEADLINE: Duration = Duration::from_millis(500);
/// The first reply also covers process and font startup.
const START_DEADLINE: Duration = Duration::from_secs(3);
/// Longest wait for the GPU process to load its driver, which a busy computer slows down.
const GPU_DEADLINE: Duration = Duration::from_secs(10);
/// Most queued inputs. The last two places are kept for the release of an admitted press
/// and for the pointer leaving.
const MAX_INPUTS: usize = 32;
/// The program that runs scripts, and the variable that names another one. It is installed
/// next to `bkpr`. Without it, widgets can't run.
const HOST: (&str, &str) = ("bkpr-widget-host", "BKPR_WIDGET_HOST");
/// The same for the program that draws on the GPU. Without it, the CPU draws everything.
const GPU: (&str, &str) = ("bkpr-widget-gpu", "BKPR_WIDGET_GPU");
/// CPU frames that take longer than this can't come 60 times a second. After this many in
/// a row, the widget moves to the GPU and stays there.
const SLOW_FRAMES: (Duration, u32) = (FRAME_INTERVAL, 8);
/// Bytes that a pipe to or from a process holds, if the system allows that many.
const PIPE_BYTES: usize = 1 << 20;
/// Largest scene passed on to the GPU process, in bytes. That process checks its content.
const MAX_SCENE: usize = 20 << 20;
/// What all widgets of this client share, across its sessions. Both queues are fair.
struct Limits {
    /// Host processes that exist, counted until they are reaped.
    running: Semaphore,
    /// Hosts working on a frame, so many widgets can't take every core.
    drawing: Semaphore,
}

impl Limits {
    const fn new(running: usize, drawing: usize) -> Self {
        Self {
            running: Semaphore::const_new(running),
            drawing: Semaphore::const_new(drawing),
        }
    }
}

static LIMITS: Limits = Limits::new(MAX_RUNNING, 2);
/// Off-card position whose release cancels a press.
const OUTSIDE: (i32, i32) = (i32::MIN / 2, i32::MIN / 2);
const MAX_ERROR_BYTES: usize = 4096;
const MAX_RECTS: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Move(i32, i32),
    Down(i32, i32),
    Up(i32, i32),
    Leave,
}

type InputTarget = (u64, Fit);

#[derive(Default)]
struct HostPointer {
    pressed: bool,
    hovered: bool,
}

impl HostPointer {
    fn deliver(
        &mut self,
        current: InputTarget,
        inputs: impl IntoIterator<Item = (InputTarget, Input)>,
        request: &mut String,
    ) {
        for (target, input) in inputs {
            if target == current {
                self.write(input, request);
            }
        }
    }

    fn cancel(&mut self, request: &mut String) {
        if self.pressed {
            self.write(Input::Up(OUTSIDE.0, OUTSIDE.1), request);
        }
        if self.hovered {
            self.write(Input::Leave, request);
        }
    }

    fn write(&mut self, input: Input, request: &mut String) {
        use std::fmt::Write as _;
        match input {
            Input::Move(x, y) => {
                self.hovered = true;
                writeln!(request, "m {x} {y}")
            }
            Input::Down(x, y) if !self.pressed => {
                self.pressed = true;
                self.hovered = true;
                writeln!(request, "d {x} {y}")
            }
            Input::Up(x, y) if self.pressed => {
                self.pressed = false;
                writeln!(request, "u {x} {y}")
            }
            Input::Leave if self.hovered => {
                self.hovered = false;
                writeln!(request, "l")
            }
            _ => return,
        }
        .expect("write to string");
    }
}

/// Where a widget may draw. Its content picks the height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    /// Width the script lays out for, in pixels.
    width: u32,
    /// Largest surface, in whole cells.
    limit: Size,
    /// Fill the limit instead of only shrinking to fit it.
    enlarge: bool,
}

/// One surface of the host: its cells and pixels, and the script's layout in it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Surface {
    cells: Size,
    pixels: (u32, u32),
    /// Pixels per layout point.
    scale: f64,
    /// Layout width in points.
    width: f64,
}

impl Area {
    /// The surface for content of this height in layout points, keeping its aspect.
    fn surface(self, height: f64) -> Option<Surface> {
        let (cell_width, cell_height) = (self.limit.cell_width, self.limit.cell_height);
        let (max_width, max_height) = self.limit.pixel_extent()?;
        // Fit rounds the host pixels out to whole cells before tiling.
        let max_width = max_width.min(MAX_SIDE.checked_div(cell_width)? * cell_width);
        let max_height = max_height.min(MAX_SIDE.checked_div(cell_height)? * cell_height);
        if max_width == 0 || max_height == 0 {
            return None;
        }
        // One layout point per 1/18 of a row keeps text near the terminal's size.
        let base = (f64::from(cell_height) / 18.0).clamp(0.25, SCALES.1);
        let (width, height) = (f64::from(self.width.max(1)), (height * base).max(1.0));
        let mut fit = (f64::from(max_width) / width).min(f64::from(max_height) / height);
        if !self.enlarge {
            fit = fit.min(1.0);
        }
        let scale = (base * fit).clamp(SCALES.0, SCALES.1);
        let fit = scale / base;
        let pixels = (
            ((width * fit).round() as u32).clamp(1, max_width),
            ((height * fit).ceil() as u32).clamp(1, max_height),
        );
        Some(Surface {
            cells: Size {
                cols: pixels.0.div_ceil(cell_width) as u16,
                rows: pixels.1.div_ceil(cell_height) as u16,
                ..self.limit
            },
            pixels,
            scale,
            width: width / base,
        })
    }
}

struct Update {
    /// A new view to apply the pixels to, after a size change.
    fit: Option<Fit>,
    revision: u64,
    pixels: PixelUpdate,
    /// Whether the terminal needs a moment for it.
    large: bool,
}

#[derive(Default)]
struct Shared {
    /// Wanted area, numbered so that returning to an old one still restarts the pixels.
    area: Option<(u64, Area)>,
    visible: bool,
    /// Time that the script wasn't told about yet.
    untold: Untold,
    /// Up to when `untold` counts. `None` until the script runs.
    counted: Option<Instant>,
    /// Visible widgets, this one included, that share the pixel budget.
    sharing: u32,
    stopped: bool,
    /// Theme colors as the host reads them, if they are known.
    colors: Option<Arc<str>>,
    inputs: VecDeque<(InputTarget, Input)>,
    ready: Option<Result<Update>>,
}

/// Passed time, in the order it passed. Going out of sight again before the script is told
/// adds to the same `hidden`.
#[derive(Debug, Default, PartialEq)]
struct Untold {
    /// In sight, before `hidden`.
    before: Duration,
    hidden: Duration,
    /// In sight, since `hidden`.
    since: Duration,
}

impl Shared {
    fn count(&mut self, now: Instant) {
        let Some(counted) = &mut self.counted else {
            return;
        };
        let passed = now.saturating_duration_since(*counted);
        *counted = now.max(*counted);
        if self.visible {
            self.untold.since += passed;
        } else {
            self.untold.hidden += passed;
        }
    }

    fn show(&mut self, visible: bool, now: Instant) {
        self.count(now);
        if self.visible && !visible {
            self.untold.before += std::mem::take(&mut self.untold.since);
        }
        self.visible = visible;
    }

    fn take_time(&mut self, now: Instant) -> Untold {
        self.count(now);
        std::mem::take(&mut self.untold)
    }
}

struct Worker {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    /// Closing it interrupts the worker's reads and writes.
    wake: UnixStream,
    _cancel: DropGuard,
}

impl Worker {
    /// Prepare the script and run it, both on a new thread that ends with this value.
    /// `prepare` runs once fewer than the allowed number of hosts are left.
    fn start(
        limits: &'static Limits,
        prepare: impl FnOnce(&CancellationToken) -> Result<Script> + Send + 'static,
    ) -> Result<Self> {
        let (wake, notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let state = Arc::clone(&shared);
        let cancel = CancellationToken::new();
        let canceled = cancel.clone();
        std::thread::Builder::new()
            .name("inline-widget".into())
            .spawn(move || {
                let admitted = futures::executor::block_on(
                    canceled.run_until_cancelled(limits.running.acquire()),
                );
                let Some(Ok(permit)) = admitted else { return };
                let result = prepare(&canceled).and_then(|script| {
                    let drawing = (&limits.drawing, &canceled);
                    run(script, permit, drawing, &state, &notify)
                });
                if let Err(error) = result {
                    state.0.lock().unwrap().ready = Some(Err(error));
                    let _ = (&notify).write_all(&[1]);
                }
            })?;
        Ok(Self {
            shared,
            wake,
            _cancel: cancel.drop_guard(),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stopped = true;
        // Both the thread that asks for frames and the one that encodes them wait.
        self.shared.1.notify_all();
    }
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
    ensure!(
        found.id == posted.id
            && found.byte_len == posted.byte_len
            && runnable(posted)
            && runnable(&found)
            && posted
                .file
                .as_ref()
                .zip(found.file.as_ref())
                .is_some_and(|(posted, found)| {
                    posted.session_id == found.session_id
                        && posted.sha256.eq_ignore_ascii_case(&found.sha256)
                }),
        "the script isn't the posted file"
    );
    String::from_utf8(bytes).context("the script isn't UTF-8 text")
}

/// Whether a history of `height` rows can show any widget below its control line.
pub(super) fn has_room(height: u16) -> bool {
    height > MIN_ROWS
}

/// Whether a reference to this attachment shows a widget slot instead of plain alt text.
pub(super) fn is_widget(file: &AttachmentDescriptor) -> bool {
    file.media_type == AttachmentMediaType::File
        && file.file.as_ref().is_some_and(|file| {
            !file.download_only && file.mime_type.eq_ignore_ascii_case(WIDGET_MIME)
        })
}

fn runnable(file: &AttachmentDescriptor) -> bool {
    is_widget(file) && (1..=MAX_SOURCE_BYTES).contains(&file.byte_len)
}

/// A command to start, with the open file it runs, if that is how it is named.
type Program = (Command, Option<File>);

/// A script, and the programs that run it and draw it.
struct Script {
    source: String,
    host: Program,
    /// Draws what the CPU can't, or not fast enough.
    gpu: Option<Program>,
}

/// Open a widget program and check that it can run and nobody else could have written it.
///
/// It must be an absolute path to a read-only file owned by root or this user. It is run
/// through the checked descriptor, so replacing the path afterwards has no effect.
fn trusted(path: &Path) -> Result<Program> {
    ensure!(
        path.is_absolute(),
        "a widget program isn't an absolute path"
    );
    let file = File::open(path).context("opening a widget program")?;
    let found = file.metadata()?;
    // SAFETY: has no preconditions.
    let user = unsafe { libc::geteuid() };
    ensure!(
        found.is_file() && [0, user].contains(&found.uid()) && found.mode() & 0o222 == 0,
        "a widget program must be a read-only file owned by you or root"
    );
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let checked = CString::new(path.as_str())?;
    // SAFETY: a terminated string that outlives the call. Unlike the mode, this also covers
    // a file system that lets nothing run.
    ensure!(
        unsafe { libc::access(checked.as_ptr(), libc::X_OK) } == 0,
        "a widget program can't be run"
    );
    Ok((Command::new(path), Some(file)))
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
    let (mut command, file) = trusted(path)?;
    if let Some(cache) = cache_root().map(|path| path.join("widget-gpu")) {
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache);
        // It only starts slower without one.
        if made.is_ok() {
            command.arg(cache);
        }
    }
    Ok((command, file))
}

/// One host process, killed and reaped on every exit path.
struct Host<'a> {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    /// Becomes readable when the widget is dropped.
    cancel: HostCancel<'a>,
    startup_cancel: Option<UnixStream>,
    // Declared last: released only after `drop` has reaped the process.
    _permit: Option<SemaphorePermit<'static>>,
}

enum HostCancel<'a> {
    Borrowed(&'a UnixStream),
    Owned(UnixStream),
}

impl HostCancel<'_> {
    fn fd(&self) -> RawFd {
        match self {
            Self::Borrowed(stream) => stream.as_raw_fd(),
            Self::Owned(stream) => stream.as_raw_fd(),
        }
    }
}

impl<'a> Host<'a> {
    fn start(
        program: &mut Program,
        permit: Option<SemaphorePermit<'static>>,
        cancel: &'a UnixStream,
    ) -> Result<Self> {
        Self::spawn(program, permit, HostCancel::Borrowed(cancel))
    }

    fn spawn(
        (command, _file): &mut Program,
        permit: Option<SemaphorePermit<'static>>,
        cancel: HostCancel<'a>,
    ) -> Result<Self> {
        let mut child = command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the widget host")?;
        let host = Self {
            input: child.stdin.take().expect("piped"),
            output: BufReader::with_capacity(PIPE_BYTES, child.stdout.take().expect("piped")),
            child,
            cancel,
            startup_cancel: None,
            _permit: permit,
        };
        for fd in [host.input.as_raw_fd(), host.output.get_ref().as_raw_fd()] {
            // SAFETY: `host` owns both descriptors, and only this side's flags change.
            let set = unsafe {
                // Only saves switches between the processes, so it may be refused.
                #[cfg(target_os = "linux")]
                libc::fcntl(fd, libc::F_SETPIPE_SZ, PIPE_BYTES as libc::c_int);
                let flags = libc::fcntl(fd, libc::F_GETFL);
                flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
            };
            ensure!(set, "preparing the widget host's pipes");
        }
        Ok(host)
    }

    /// Wait until the descriptor is ready. Fails at the deadline or once canceled.
    fn wait(&self, fd: RawFd, events: libc::c_short, deadline: Instant) -> Result<()> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "it took too long to draw");
            let mut polls = [
                libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.cancel.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.startup_cancel.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let descriptors = if self.startup_cancel.is_some() { 3 } else { 2 };
            // SAFETY: initialized entries whose descriptors outlive the call.
            let count =
                unsafe { libc::poll(polls.as_mut_ptr(), descriptors, left.as_millis() as i32 + 1) };
            ensure!(
                polls[1].revents == 0 && polls[2].revents == 0,
                "it was stopped"
            );
            if count > 0 {
                ensure!(Instant::now() < deadline, "it took too long to draw");
                return Ok(());
            }
        }
    }

    fn write(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<()> {
        while !bytes.is_empty() {
            self.wait(self.input.as_raw_fd(), libc::POLLOUT, deadline)?;
            match self.input.write(bytes) {
                Ok(count) => bytes = &bytes[count..],
                Err(error) if retry(&error) => {}
                Err(_) => bail!("its process ended early"),
            }
        }
        Ok(())
    }

    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<()> {
        let mut done = 0;
        while done < bytes.len() {
            if self.output.buffer().is_empty() {
                self.wait(self.output.get_ref().as_raw_fd(), libc::POLLIN, deadline)?;
            }
            match self.output.read(&mut bytes[done..]) {
                Ok(0) => bail!("its process ended early"),
                Ok(count) => done += count,
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn number(&mut self, deadline: Instant) -> Result<u32> {
        let mut bytes = [0; 4];
        self.read(&mut bytes, deadline)?;
        Ok(u32::from_le_bytes(bytes))
    }
}

fn retry(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

impl Drop for Host<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often a widget may start its GPU process. Graphics drivers do crash now and then,
/// but a widget that keeps causing it stays on the CPU.
const GPU_STARTS: u8 = 2;

/// The process that draws one widget on the GPU. It gets scenes, never the script.
struct Gpu {
    program: Option<Program>,
    starts_left: u8,
    state: GpuState,
    /// Why it isn't there.
    why: String,
}

enum GpuState {
    Off,
    Starting {
        ready: mpsc::Receiver<Option<GpuReady>>,
        _cancel: UnixStream,
    },
    Drawing(Host<'static>),
}

struct GpuReady {
    host: Host<'static>,
    fill_cache: bool,
}

impl Gpu {
    fn new(program: Option<Program>) -> Self {
        Self {
            starts_left: if program.is_some() { GPU_STARTS } else { 0 },
            program,
            state: GpuState::Off,
            why: "none is set up".into(),
        }
    }

    /// Start the process, unless it runs or was started often enough.
    fn start(&mut self, cancel: &UnixStream, deadline: Instant) {
        if let (GpuState::Off, Some(program), 1..) =
            (&self.state, &mut self.program, self.starts_left)
        {
            self.starts_left -= 1;
            match Self::startup(program, cancel, deadline) {
                Ok(state) => self.state = state,
                Err(error) => self.stop(format!("{error:#}")),
            }
        }
    }

    fn startup(program: &mut Program, cancel: &UnixStream, deadline: Instant) -> Result<GpuState> {
        let (stop, starting) = UnixStream::pair()?;
        let mut host = Host::spawn(program, None, HostCancel::Owned(cancel.try_clone()?))?;
        host.startup_cancel = Some(starting);
        let (send, ready) = mpsc::channel();
        // Startup must expire even when there are no frames or the frame pipeline is full.
        std::thread::Builder::new()
            .name("widget-gpu-start".into())
            .spawn(move || {
                let mut status = [1];
                let reply = if host.read(&mut status, deadline).is_ok() && matches!(status, [0 | 2])
                {
                    host.startup_cancel = None;
                    Some(GpuReady {
                        host,
                        fill_cache: status == [2],
                    })
                } else {
                    drop(host);
                    None
                };
                let _ = send.send(reply);
            })?;
        Ok(GpuState::Starting {
            ready,
            _cancel: stop,
        })
    }

    /// Let the next start be quick: a second run, which gets no widget data, stores what
    /// the driver compiled. It ends by itself.
    fn fill_cache(&self) {
        static DONE: AtomicBool = AtomicBool::new(false);
        let Some((program, _file)) = &self.program else {
            return;
        };
        if DONE.swap(true, Ordering::Relaxed) {
            return;
        }
        let filling = Command::new(program.get_program())
            .args(program.get_args())
            .arg("fill")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = filling {
            // Only reaps it. Without a thread, it stays a zombie until this client exits.
            let _ = std::thread::Builder::new()
                .name("widget-cache".into())
                .spawn(move || child.wait());
        }
    }

    /// End the process.
    fn stop(&mut self, why: String) {
        self.state = GpuState::Off;
        self.why = why;
    }

    /// Finish starting. Returns whether it can draw from now on.
    fn finish(&mut self, wait: bool) -> bool {
        if let GpuState::Starting { ready, .. } = &self.state {
            let reply = if wait {
                ready.recv().ok().flatten()
            } else {
                match ready.try_recv() {
                    Ok(reply) => reply,
                    Err(mpsc::TryRecvError::Empty) => return false,
                    Err(mpsc::TryRecvError::Disconnected) => None,
                }
            };
            match reply {
                Some(GpuReady { host, fill_cache }) => {
                    self.state = GpuState::Drawing(host);
                    if fill_cache {
                        self.fill_cache();
                    }
                }
                None => self.stop("no usable graphics driver".into()),
            }
        }
        matches!(self.state, GpuState::Drawing(_))
    }
}

/// The changed parts of one frame, on their way to be encoded.
#[derive(Default)]
struct Picture {
    on_gpu: bool,
    /// The cells and pixels of a new surface, which starts empty.
    surface: Option<(Fit, (u32, u32))>,
    revision: u64,
    rects: Vec<[u32; 4]>,
    /// RGBA pixels of all rectangles, one after the other.
    pixels: Vec<u8>,
}

/// Encode pictures in order until the other end is gone or the widget stops.
///
/// Runs beside `run`, so the next frame can be drawn meanwhile. The channel has no room of
/// its own: at most one picture is encoded or waits for the client, and one waits here.
fn encode(
    pictures: mpsc::Receiver<Picture>,
    emptied: mpsc::Sender<Picture>,
    (lock, changed): &(Mutex<Shared>, Condvar),
    mut notify: &UnixStream,
) -> Result<()> {
    let mut target: Option<(TileDamage, u32, Vec<u8>)> = None;
    let mut publish_at = Instant::now();
    for mut picture in pictures {
        let budget = if picture.on_gpu {
            GPU_PIXEL_BUDGET
        } else {
            PIXEL_BUDGET
        };
        let revision = picture.revision;
        {
            let shared = lock.lock().unwrap();
            if shared.stopped {
                return Ok(());
            }
            if shared.area.is_some_and(|(wanted, _)| wanted != revision) {
                let _ = emptied.send(picture);
                continue;
            }
        }
        let surface = picture.surface.take();
        if let Some((fit, (width, height))) = surface {
            let mut damage = TileDamage::new(fit);
            damage.set_fixed(true);
            let pixels = vec![0; width as usize * height as usize * 4];
            target = Some((damage, width, pixels));
        }
        let (damage, width, pixels) = target.as_mut().context("widget size")?;
        let mut rest = &picture.pixels[..];
        for &[x0, y0, x1, y1] in &picture.rects {
            for y in y0..y1 {
                let row = y as usize * *width as usize;
                let row = (row + x0 as usize) * 4..(row + x1 as usize) * 4;
                let (new, left) = rest.split_at(row.len());
                pixels[row].copy_from_slice(new);
                rest = left;
            }
            damage.damage(x0..x1, y0..y1);
        }
        // Its memory is used again, if anyone still wants it.
        let _ = emptied.send(picture);
        let generation = crate::graphical_view::next_generation()?;
        let Some(pixels) = damage.rasterize(pixels, PixelFormat::Rgba, generation)? else {
            continue;
        };
        let bytes = pixels.tile_bytes();
        let mut shared = lock.lock().unwrap();
        while !shared.stopped && shared.area.is_none_or(|(wanted, _)| wanted == revision) {
            if shared.ready.is_some() {
                shared = changed.wait(shared).unwrap();
            } else if let Some(left) = publish_at.checked_duration_since(Instant::now()) {
                shared = changed.wait_timeout(shared, left).unwrap().0;
            } else {
                break;
            }
        }
        if shared.stopped {
            return Ok(());
        }
        if shared.area.is_some_and(|(wanted, _)| wanted != revision) {
            continue;
        }
        let share = bytes as u64 * u64::from(shared.sharing.max(1)) * 1_000_000 / budget;
        publish_at = Instant::now() + Duration::from_micros(share);
        let large = bytes >= LARGE_UPDATE;
        shared.ready = Some(Ok(Update {
            fit: surface.map(|surface| surface.0),
            revision,
            pixels,
            large,
        }));
        drop(shared);
        let _ = notify.write_all(&[1]);
    }
    Ok(())
}

fn run(
    script: Script,
    permit: SemaphorePermit<'static>,
    drawing: (&Semaphore, &CancellationToken),
    state: &(Mutex<Shared>, Condvar),
    notify: &UnixStream,
) -> Result<()> {
    std::thread::scope(|scope| {
        let (send, pictures) = mpsc::sync_channel(0);
        let (emptied, reuse) = mpsc::channel();
        let encoder = std::thread::Builder::new()
            .name("inline-encoder".into())
            .spawn_scoped(scope, move || encode(pictures, emptied, state, notify))?;
        // Ends the encoder by dropping its channel.
        let result = produce(script, permit, drawing, (send, reuse), state, notify);
        if result.is_err() {
            // A failed producer has no more deltas to preserve behind a terminal fence.
            state.0.lock().unwrap().stopped = true;
            state.1.notify_all();
        }
        encoder.join().expect("encoder panicked").and(result)
    })
}

/// Ask for frames and pass them on, until the widget stops.
fn produce(
    Script {
        source,
        host: program,
        gpu,
    }: Script,
    permit: SemaphorePermit<'static>,
    (drawing, canceled): (&Semaphore, &CancellationToken),
    (encoder, reuse): (mpsc::SyncSender<Picture>, mpsc::Receiver<Picture>),
    state: &(Mutex<Shared>, Condvar),
    notify: &UnixStream,
) -> Result<()> {
    let (lock, changed) = state;
    let mut start = Some((program, permit));
    let mut gpu = Gpu::new(gpu);
    let mut scene = Vec::new();
    let mut slow = 0;
    // The next frame must hold the whole picture: another process draws it.
    let mut whole = false;
    // The surface is new and no frame of it was published yet.
    let mut unseen = false;
    let mut host = None;
    let mut area: Option<(u64, Area)> = None;
    let mut target: Option<(Surface, Fit)> = None;
    let mut inputs = VecDeque::new();
    let mut pointer = HostPointer::default();
    let mut picture = Picture::default();
    // The content's height in layout points, once it has been laid out.
    let mut height = None;
    // No frame starts before `ready`, whatever asks for it. `due` is when the widget
    // itself wants the next one.
    let mut ready = Instant::now();
    let mut due = Some(ready);
    // The content may pick another size from `resizable` on, or at once while `settling`:
    // the first frame in a new area only measures it.
    let mut resizable = ready;
    let mut settling = true;
    let mut request = String::new();
    let mut colors: Option<Arc<str>> = None;
    loop {
        request.clear();
        let mut moved = false;
        {
            let mut shared = lock.lock().unwrap();
            loop {
                if shared.stopped {
                    return Ok(());
                }
                let work = shared.visible && shared.area.is_some();
                let asked =
                    shared.area != area || !shared.inputs.is_empty() || shared.colors != colors;
                let at = if asked { Some(ready) } else { due };
                shared = match at.filter(|_| work) {
                    Some(at) => {
                        let left = at.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        changed.wait_timeout(shared, left).unwrap().0
                    }
                    None => changed.wait(shared).unwrap(),
                };
            }
        }
        let turn = futures::executor::block_on(canceled.run_until_cancelled(drawing.acquire()));
        let Some(Ok(turn)) = turn else { return Ok(()) };
        let (now, sharing, time, recolor);
        {
            let mut shared = lock.lock().unwrap();
            if !shared.visible || shared.area.is_none() {
                // It went out of sight while others drew.
                continue;
            }
            now = Instant::now();
            time = shared.take_time(now);
            if shared.area != area {
                area = shared.area;
                moved = true;
                settling = true;
            }
            sharing = shared.sharing.max(1);
            recolor = shared.colors != colors;
            if recolor {
                colors.clone_from(&shared.colors);
            }
            std::mem::swap(&mut inputs, &mut shared.inputs);
        }
        let (revision, wanted) = area.expect("sized");
        // Before the first layout, any height does: that frame only measures.
        let guess = f64::from(wanted.limit.rows) * 18.0;
        let surface = wanted
            .surface(height.unwrap_or(guess))
            .context("widget size")?;
        let starting = start.is_some();
        if let Some((mut program, permit)) = start.take() {
            host = Some(Host::start(&mut program, Some(permit), notify)?);
            // Its clock starts now, not when it was asked for.
            lock.lock().unwrap().counted = Some(Instant::now());
        }
        let host = host.as_mut().expect("started");
        let resized = target.as_ref().is_none_or(|target| target.0 != surface);
        let promoting = matches!(&gpu.state, GpuState::Starting { .. });
        let on_gpu = gpu.finish(false);
        whole |= promoting && on_gpu;
        let fresh = moved || resized && now >= resizable || whole && !on_gpu;
        unseen |= fresh;
        if fresh {
            resizable = now + RESIZE_INTERVAL;
            let (width, height) = surface.pixels;
            let fit = Fit::new(surface.pixels, surface.cells).context("widget size")?;
            if moved || resized {
                // A gesture belongs to the old layout, even if its release is still queued.
                pointer.cancel(&mut request);
            }
            target = Some((surface, fit));
            let micros = |value: f64| (value * 1e6).round() as u64;
            let (scale, layout) = (micros(surface.scale), micros(surface.width));
            use std::fmt::Write as _;
            writeln!(request, "s {width} {height} {scale} {layout}").expect("write to string");
        }
        if recolor && let Some(colors) = &colors {
            use std::fmt::Write as _;
            writeln!(request, "c {colors}").expect("write to string");
        }
        if starting {
            request.insert_str(0, &format!("w {}\n{source}", source.len()));
        }
        let (surface, fit) = target.expect("sized");
        pointer.deliver((revision, fit), inputs.drain(..), &mut request);
        let mut elapsed = time.since;
        if !request.is_empty() && !starting {
            // That time passed before the inputs.
            request.insert_str(0, &format!("t {}\n", elapsed.as_micros()));
            elapsed = Duration::ZERO;
        }
        // A slow frame isn't a pause: only time out of sight stops the script's timers.
        if !time.hidden.is_zero() {
            let (before, hidden) = (time.before.as_micros(), time.hidden.as_micros());
            request.insert_str(0, &format!("t {before}\np {hidden}\n"));
        }
        let kind = if on_gpu { 'v' } else { 'f' };
        request.push_str(&format!("{kind} {}\n", elapsed.as_micros()));
        let patience = |first| {
            if first {
                START_DEADLINE
            } else {
                REPLY_DEADLINE
            }
        };
        let deadline = now + patience(starting);
        host.write(request.as_bytes(), deadline)?;
        let whole_now = std::mem::take(&mut whole);
        let mut reply = match reply(host, &mut scene, deadline)? {
            Some(reply) => reply,
            None if on_gpu => {
                gpu.stop("it uses an unsupported effect".into());
                gpu.starts_left = 0;
                (whole, ready, due) = (true, now, Some(now));
                continue;
            }
            None => {
                // Others may draw while the driver loads.
                drop(turn);
                while !gpu.finish(true) {
                    ensure!(gpu.starts_left > 0, "it needs a GPU: {}", gpu.why);
                    gpu.start(notify, Instant::now() + GPU_DEADLINE);
                }
                (whole, ready, due) = (true, now, Some(now));
                continue;
            }
        };
        // What this frame used of a core here, as the rest is mostly the GPU's work.
        let scripted = on_gpu.then(|| now.elapsed());
        let drawn = match &mut gpu.state {
            GpuState::Drawing(gpu) => {
                let deadline = Instant::now() + patience(whole_now);
                let whole = fresh || whole_now;
                draw(gpu, &scene, whole, surface.pixels, &mut picture, deadline)
            }
            _ => Ok(rectangles(host, surface.pixels, &mut picture, deadline)?),
        };
        match drawn {
            Ok(()) => reply.bytes = picture.pixels.len() as u64,
            Err(error) => {
                // The CPU takes over, or says that it can't.
                gpu.stop(format!("{error:#}"));
                (whole, ready, due) = (true, now, Some(now));
                continue;
            }
        }
        drop(turn);
        slow = match now.elapsed() > SLOW_FRAMES.0 && !on_gpu && !starting {
            true => slow + 1,
            false => 0,
        };
        if slow >= SLOW_FRAMES.1 {
            gpu.start(notify, Instant::now() + GPU_DEADLINE);
        }
        // Rest at least as long as this frame kept a core busy, and as its pixels are worth
        // in this widget's share, so a busy one can't fill a core or the terminal.
        let budget = if on_gpu {
            GPU_PIXEL_BUDGET
        } else {
            PIXEL_BUDGET
        };
        let share = Duration::from_micros(reply.bytes * u64::from(sharing) * 1_000_000 / budget);
        let busy = scripted.unwrap_or_else(|| now.elapsed());
        ready = now + FRAME_INTERVAL.max(busy * 2).max(share);
        due = reply.next.map(|next| ready.max(now + next));
        height = Some(reply.height);
        if wanted.surface(reply.height) != Some(surface) {
            if std::mem::take(&mut settling) {
                (ready, due, resizable) = (now, Some(now), now);
                continue;
            }
            let at = ready.max(resizable);
            due = Some(due.map_or(at, |due| due.min(at)));
        }
        settling = false;
        if reply.bytes == 0 && !unseen {
            continue;
        }
        if lock.lock().unwrap().area != area {
            continue;
        }
        picture.surface = std::mem::take(&mut unseen).then_some((fit, surface.pixels));
        picture.revision = revision;
        picture.on_gpu = on_gpu;
        if encoder.send(picture).is_err() {
            // It stopped, or failed and says so itself.
            return Ok(());
        }
        picture = reuse.try_recv().unwrap_or_default();
    }
}

/// What one frame said, besides its pixels.
struct Reply {
    /// Wanted delay before the next frame, unless the widget is at rest.
    next: Option<Duration>,
    /// Content height in layout points.
    height: f64,
    /// Pixel bytes received.
    bytes: u64,
}

/// Fail with the text a process sent after its failure status.
fn failure(host: &mut Host<'_>, deadline: Instant) -> Result<()> {
    let length = host.number(deadline)? as usize;
    ensure!(length <= MAX_ERROR_BYTES, "malformed widget reply");
    let mut error = vec![0; length];
    host.read(&mut error, deadline)?;
    bail!("{}", String::from_utf8_lossy(&error))
}

/// Read what comes before one frame's pixels, or instead of them its scene. `None` means
/// this way of drawing can't show the frame.
fn reply(host: &mut Host<'_>, scene: &mut Vec<u8>, deadline: Instant) -> Result<Option<Reply>> {
    let mut status = [0];
    host.read(&mut status, deadline)?;
    match status {
        [0 | 2] => {}
        [3] => return Ok(None),
        _ => failure(host, deadline)?,
    }
    let next = host.number(deadline)?;
    let height = f64::from(host.number(deadline)?) / 1000.0;
    if status == [2] {
        let length = host.number(deadline)? as usize;
        ensure!(length <= MAX_SCENE, "malformed widget reply");
        scene.resize(length, 0);
        host.read(scene, deadline)?;
    }
    Ok(Some(Reply {
        next: (next != u32::MAX).then(|| Duration::from_micros(next.into())),
        height,
        bytes: 0,
    }))
}

/// Draw a scene on the GPU and read what changed.
fn draw(
    gpu: &mut Host<'_>,
    scene: &[u8],
    whole: bool,
    size: (u32, u32),
    picture: &mut Picture,
    deadline: Instant,
) -> Result<()> {
    let header = [size.0, size.1, u32::from(whole), scene.len() as u32];
    gpu.write(header.map(u32::to_le_bytes).as_flattened(), deadline)?;
    gpu.write(scene, deadline)?;
    let mut status = [0];
    gpu.read(&mut status, deadline)?;
    if status != [0] {
        failure(gpu, deadline)?;
    }
    rectangles(gpu, size, picture, deadline)
}

/// Read the changed parts of one frame, replacing the ones in `picture`.
fn rectangles(
    host: &mut Host<'_>,
    (width, height): (u32, u32),
    picture: &mut Picture,
    deadline: Instant,
) -> Result<()> {
    picture.rects.clear();
    picture.pixels.clear();
    let count = host.number(deadline)?;
    ensure!(count <= MAX_RECTS, "malformed widget reply");
    // All rectangles of a frame together carry at most one full surface.
    let mut bytes_left = u64::from(width) * u64::from(height) * 4;
    for _ in 0..count {
        let mut rect = [0; 4];
        for side in &mut rect {
            *side = host.number(deadline)?;
        }
        let [x0, y0, x1, y1] = rect;
        ensure!(
            x0 < x1 && x1 <= width && y0 < y1 && y1 <= height,
            "malformed widget reply"
        );
        let bytes = u64::from(x1 - x0) * u64::from(y1 - y0) * 4;
        bytes_left = bytes_left
            .checked_sub(bytes)
            .context("malformed widget reply")?;
        let start = picture.pixels.len();
        picture.pixels.resize(start + bytes as usize, 0);
        host.read(&mut picture.pixels[start..], deadline)?;
        picture.rects.push(rect);
    }
    Ok(())
}

/// One reference to a widget: the post and the position among its image references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) sequence: u64,
    pub(super) image: usize,
}

#[derive(Clone, Copy)]
struct Displayed {
    target: InputTarget,
    origin: (i32, i32),
    enlarged: bool,
}

/// One started reference, until its channel is left or it runs again.
struct Item {
    key: Key,
    surface: &'static str,
    /// Gone after a failure.
    worker: Option<Worker>,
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
        let (worker, failure) = match Worker::start(&LIMITS, prepare) {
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
            .filter_map(|item| Some(item.worker.as_ref()?.wake.as_raw_fd()))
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
        worker: Option<Worker>,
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
            let area = self.area.map(|area| (self.revision, area));
            let mut shared = worker.shared.0.lock().unwrap();
            let recolor = colors.is_some() && shared.colors != *colors;
            let wake = shared.visible != shown || shared.area != area || shown && recolor;
            shared.area = area;
            shared.sharing = sharing;
            if recolor {
                shared.colors.clone_from(colors);
            }
            if wake {
                shared.show(shown, Instant::now());
                drop(shared);
                worker.shared.1.notify_all();
            }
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
        let mut bytes = [0; 64];
        while matches!(worker.wake.read(&mut bytes), Ok(count) if count > 0) {}
        let mut shared = worker.shared.0.lock().unwrap();
        if fenced
            && matches!(&shared.ready, Some(Ok(update)) if update.large && update.revision == self.revision)
        {
            return false;
        }
        let Some(ready) = shared.ready.take() else {
            return false;
        };
        drop(shared);
        worker.shared.1.notify_all();
        match ready {
            Err(error) => {
                self.failure = Some(safe_text(&format!("{error:#}")));
                self.worker = None;
                self.view = None;
                self.pressed = false;
                self.remount();
                true
            }
            Ok(update) => {
                if update.revision != self.revision {
                    return false;
                }
                let mut repaint = false;
                if let Some(fit) = update.fit {
                    let maximized = self.area.is_some_and(|area| area.enlarge);
                    let rows = Some(fit.viewport().rows);
                    self.view_revision = update.revision;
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
                    view.apply(update.pixels, transports);
                    *large |= update.large;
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

    /// Queue an input, or refuse it. Never refuses a release or a leave.
    fn send(&self, input: Input) -> bool {
        let (Some(worker), Some(displayed)) = (&self.worker, self.displayed) else {
            return false;
        };
        let (lock, changed) = &*worker.shared;
        let mut shared = lock.lock().unwrap();
        let inputs = &mut shared.inputs;
        // Only the latest of successive hover positions for this target matters.
        let replaces = matches!(input, Input::Move(..) | Input::Leave)
            && matches!(
                inputs.back(),
                Some((target, Input::Move(..) | Input::Leave)) if *target == displayed.target
            );
        let length = inputs.len() - usize::from(replaces);
        if length >= MAX_INPUTS - 2 && !matches!(input, Input::Up(..) | Input::Leave) {
            return false;
        }
        if replaces {
            inputs.pop_back();
        }
        inputs.push_back((displayed.target, input));
        drop(shared);
        changed.notify_all();
        true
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
#[path = "../../../experiments/psychoscript-widget/src/wire.rs"]
mod host_wire;

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_host_can_decode_each_client_palette_role_and_admit_its_limits() {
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

        assert_eq!(MAX_SIDE, host_wire::MAX_SIDE);
        assert_eq!(MAX_SOURCE_BYTES as usize, host_wire::MAX_SOURCE);
        assert_eq!(MAX_RECTS as usize, host_wire::MAX_RECTS);
        assert_eq!(MAX_SCENE, host_wire::MAX_SCENE);
        const { assert!(MAX_ERROR_BYTES >= host_wire::MAX_ERROR) };
        for scale in [SCALES.0, SCALES.1] {
            assert!(host_wire::SCALES.contains(&(scale as f32)));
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

    fn with_worker(worker: Worker) -> InlineWidgets {
        InlineWidgets {
            items: vec![Item::new(KEY, SURFACES[0], Some(worker), None)],
            ..InlineWidgets::default()
        }
    }

    impl InlineWidgets {
        /// A running widget of `rows` rows whose host never answers.
        pub(in crate::app) fn unanswered(key: Key, rows: Option<u16>) -> Self {
            let mut widgets = with_worker(Worker {
                shared: Arc::default(),
                wake: UnixStream::pair().unwrap().0,
                _cancel: CancellationToken::new().drop_guard(),
            });
            widgets.items[0].key = key;
            widgets.items[0].rows = rows;
            widgets.revision = 1;
            widgets
        }

        fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
            let worker = self.items[0].worker.as_ref().unwrap();
            worker.shared.0.lock().unwrap()
        }
    }

    // The check goes through `/proc`, and only Linux runs these programs.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_program_that_can_run_and_nobody_can_change_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host");
        assert!(trusted(&path).is_err(), "absent");
        std::fs::write(&path, "").unwrap();
        for (mode, usable) in [
            (0o555, true),
            (0o500, true),
            (0o444, false),
            (0o755, false),
            (0o575, false),
        ] {
            std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
            assert_eq!(trusted(&path).is_ok(), usable, "{mode:o}");
        }
        assert!(trusted(directory.path()).is_err(), "a directory");
        assert!(trusted(Path::new("host")).is_err(), "relative");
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
        widgets
            .shared()
            .inputs
            .drain(..)
            .map(|(_, input)| input)
            .collect()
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
            let surface = area.surface(height).unwrap();
            let (width, height) = surface.cells.pixel_extent().unwrap();
            assert!(width <= MAX_SIDE && height <= MAX_SIDE);
            assert!(Fit::new(surface.pixels, surface.cells).is_some());
        }
        area.limit.cell_width = MAX_SIDE + 1;
        assert!(area.surface(100.0).is_none());
    }

    #[test]
    fn opaque_viewer_pauses_widgets_until_reveal_but_live_viewer_draws() {
        let mut widgets = placed((0, 0));
        assert!(widgets.set_covered(true));
        assert!(paint(&mut widgets, (0, 0), 40).is_none());
        assert!(!widgets.shared().visible);
        let counted = Instant::now();
        widgets.shared().counted = Some(counted);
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
            let fit = Fit::new(source, size).unwrap();
            let picture = Picture {
                on_gpu: false,
                revision: widgets.items[0].revision,
                surface: Some((fit, source)),
                rects: vec![[0, 0, 1, 1]],
                pixels: vec![255; 4],
            };
            let (send, receive) = mpsc::channel();
            send.send(picture).unwrap();
            drop(send);
            let worker = widgets.items[0].worker.as_ref().unwrap();
            let (_read, notify) = UnixStream::pair().unwrap();
            encode(receive, mpsc::channel().0, &worker.shared, &notify).unwrap();
            widgets.poll_with_fence(&mut Vec::new(), true);
            widgets.shared().ready.is_some()
        };
        assert!(!queue(32));
        assert!(queue(512));
        assert!(!widgets.take_large());
        widgets.poll_with_fence(&mut Vec::new(), false);
        assert!(widgets.take_large());
        widgets.shared().ready = Some(Err(anyhow::anyhow!("host quit")));
        assert!(widgets.poll_with_fence(&mut Vec::new(), true));
        assert_eq!(widgets.items[0].failure.as_deref(), Some("host quit"));
    }

    fn shell(script: &str) -> Program {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script, "widget-fixture"])
            .arg(std::env::var_os("PATH").unwrap_or_default());
        (command, None)
    }

    fn script(host: &str, gpu: Option<&str>) -> Script {
        Script {
            source: "x\n".into(),
            host: shell(host),
            gpu: gpu.map(shell),
        }
    }

    fn recording_host(log: &Path, kinds: &str) -> Script {
        let mut fixture = script(
            r#"while read -r line; do case $line in [$3]*) printf '%s\n' "$line" >> "$2";; esac
                case $line in f*) printf '\0\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done"#,
            None,
        );
        fixture.host.0.arg(log).arg(kinds);
        fixture
    }

    fn limits() -> &'static Limits {
        Box::leak(Box::new(Limits::new(1, 1)))
    }

    fn host<'a>(script: &str, cancel: &'a UnixStream) -> Host<'a> {
        Host::start(
            &mut shell(script),
            limits().running.try_acquire().ok(),
            cancel,
        )
        .unwrap()
    }

    // Hosts get no PATH. Only the exact-length binary reader restores the fixture PATH.
    /// Answers every frame request with "at rest, 90 points high, nothing changed".
    const STILL: &str = r"while read -r line; do case $line in f*)
        printf '\0\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done";

    fn settle(widgets: &mut InlineWidgets, done: impl Fn(&InlineWidgets) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(widgets) {
            assert!(Instant::now() < end, "{:?}", widgets.items[0].failure);
            let mut wake = libc::pollfd {
                fd: widgets.wake_fds().next().expect("running"),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized descriptor owned by `widgets`.
            unsafe { libc::poll(&mut wake, 1, 1000) };
            widgets.poll_with_fence(&mut Vec::new(), false);
        }
    }

    #[test]
    fn a_host_that_ignores_its_input_ends_at_the_deadline_or_when_dropped() {
        let (wake, cancel) = UnixStream::pair().unwrap();
        // More than a pipe holds, so the write has to wait.
        let bytes = vec![b'x'; 2 * PIPE_BYTES];
        let mut stalled = host("kill -STOP $$", &cancel);
        let error = stalled.write(&bytes, Instant::now() + Duration::from_millis(50));
        assert_eq!(error.unwrap_err().to_string(), "it took too long to draw");
        let far = Instant::now() + Duration::from_secs(60);
        std::thread::scope(|scope| {
            let write = scope.spawn(|| {
                let mut stalled = host("kill -STOP $$", &cancel);
                let write = stalled.write(&bytes, far).unwrap_err();
                let read = stalled.read(&mut [0], far).unwrap_err();
                let id = stalled.child.id();
                drop(stalled);
                (write.to_string(), read.to_string(), id)
            });
            drop(wake);
            let (write, read, id) = write.join().unwrap();
            assert_eq!([write, read], ["it was stopped", "it was stopped"]);
            assert!(!Path::new(&format!("/proc/{id}")).exists(), "not reaped");
        });
    }

    #[test]
    fn the_next_host_starts_only_after_the_previous_one_is_reaped() {
        let limits = limits();
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("pid");
        let mut script = script(r#"echo $$ > "$2"; kill -STOP $$"#, None);
        script.host.0.arg(&file);
        let prepare = move |_: &CancellationToken| Ok(script);
        let mut first = with_worker(Worker::start(limits, prepare).unwrap());
        paint(&mut first, (0, 0), 40);
        let end = Instant::now() + Duration::from_secs(2);
        let first_id = loop {
            assert!(Instant::now() < end);
            match std::fs::read_to_string(&file) {
                Ok(id) if id.ends_with('\n') => break id,
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        // Widgets stopped while they wait never prepare anything.
        for _ in 0..20 {
            drop(Worker::start(limits, |_| panic!("admitted after Stop")).unwrap());
        }
        let (send, receive) = std::sync::mpsc::channel();
        let _second = Worker::start(limits, move |_| {
            let alive = Path::new(&format!("/proc/{}", first_id.trim())).exists();
            send.send(alive).unwrap();
            bail!("enough")
        })
        .unwrap();
        assert!(receive.recv_timeout(Duration::from_millis(100)).is_err());
        first.retire(KEY);
        assert!(!receive.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn the_content_picks_the_rows_and_an_old_width_still_draws() {
        let prepare = |_: &CancellationToken| Ok(script(STILL, None));
        let mut widgets = with_worker(Worker::start(limits(), prepare).unwrap());
        assert_eq!(paint(&mut widgets, (0, 0), 40), None);
        assert_eq!(widgets.rows(KEY, 20), 0, "nothing is reserved yet");
        let columns = |widgets: &InlineWidgets| {
            let view = widgets.items[0].view.as_ref()?;
            Some(view.fit().viewport().cols)
        };
        settle(&mut widgets, |widgets| columns(widgets) == Some(40));
        assert_eq!(widgets.rows(KEY, 20), 5, "90 points at 18 a row");
        paint(&mut widgets, (0, 0), 30);
        paint(&mut widgets, (0, 0), 40);
        widgets.items[0].view = None;
        settle(&mut widgets, |widgets| columns(widgets) == Some(40));
    }

    #[test]
    fn a_widgets_clock_starts_with_its_process_and_counts_a_whole_pause() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("requests");
        let script = recording_host(&log, "ptf");
        let mut widgets = with_worker(Worker::start(limits(), move |_| Ok(script)).unwrap());
        let pause = Duration::from_millis(300);
        // Nothing runs until the widget is in sight.
        std::thread::sleep(pause);
        paint(&mut widgets, (0, 0), 40);
        settle(&mut widgets, |widgets| widgets.items[0].view.is_some());
        submit_card(&mut widgets);
        let read = || std::fs::read_to_string(&log).unwrap();
        assert_eq!(read().lines().next(), Some("f 0"));
        std::thread::sleep(pause);
        let before = read().lines().count();
        assert!(widgets.items[0].send(Input::Move(1, 1)));
        let end = Instant::now() + Duration::from_secs(10);
        while read().lines().count() < before + 2 {
            assert!(Instant::now() < end, "{}", read());
            std::thread::sleep(Duration::from_millis(5));
        }
        let requests = read();
        let mut later = requests.lines().skip(before);
        let passed = later.next().and_then(|line| line.strip_prefix("t "));
        let passed: u128 = passed.expect("time passes first").parse().unwrap();
        assert!(passed >= pause.as_micros(), "{passed}");
        assert_eq!(later.next(), Some("f 0"));
        // Out of sight, time is told apart from the rest.
        let before = read().lines().count();
        paint(&mut widgets, (0, 100), 40);
        std::thread::sleep(pause);
        paint(&mut widgets, (0, 0), 40);
        assert!(widgets.items[0].send(Input::Move(2, 2)));
        while read().lines().count() < before + 4 {
            assert!(Instant::now() < end, "{}", read());
            std::thread::sleep(Duration::from_millis(5));
        }
        let requests = read();
        let mut later = requests.lines().skip(before);
        assert!(later.next().is_some_and(|line| line.starts_with("t ")));
        let away = later.next().and_then(|line| line.strip_prefix("p "));
        let away: u128 = away.expect("then the pause").parse().unwrap();
        assert!(away >= pause.as_micros(), "{away}");
        assert!(later.next().is_some_and(|line| line.starts_with("t ")));
    }

    #[test]
    fn time_is_told_in_the_order_it_passed() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let time = |before, hidden, since| Untold {
            before: Duration::from_millis(before),
            hidden: Duration::from_millis(hidden),
            since: Duration::from_millis(since),
        };
        let mut shared = Shared::default();
        // Nothing counts before the script runs.
        shared.show(true, at(0));
        assert_eq!(shared.take_time(at(50)), time(0, 0, 0));
        shared.counted = Some(at(100));
        // Hidden and shown again within one turn, once and twice.
        shared.show(false, at(1000));
        shared.show(true, at(6000));
        assert_eq!(shared.take_time(at(6200)), time(900, 5000, 200));
        shared.show(false, at(6300));
        shared.show(true, at(6400));
        shared.show(false, at(6600));
        shared.show(true, at(7000));
        assert_eq!(shared.take_time(at(7050)), time(300, 500, 50));
        // Drawing again without a change doesn't start anything over.
        shared.show(true, at(7060));
        assert_eq!(shared.take_time(at(7100)), time(0, 0, 50));
    }

    #[test]
    fn a_widget_hidden_while_others_draw_waits_until_it_is_back() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("requests");
        let script = recording_host(&log, "ptmf");
        let limits = limits();
        let mut widgets = with_worker(Worker::start(limits, move |_| Ok(script)).unwrap());
        paint(&mut widgets, (0, 0), 40);
        settle(&mut widgets, |widgets| widgets.items[0].view.is_some());
        submit_card(&mut widgets);
        let read = || std::fs::read_to_string(&log).unwrap();
        // Another widget draws, and this one wants to.
        let busy = futures::executor::block_on(limits.drawing.acquire()).unwrap();
        let before = read().lines().count();
        assert!(widgets.items[0].send(Input::Move(1, 1)));
        std::thread::sleep(Duration::from_millis(50));
        paint(&mut widgets, (0, 100), 40);
        let hidden = Instant::now();
        drop(busy);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(read().lines().count(), before, "{}", read());
        let away = hidden.elapsed();
        paint(&mut widgets, (0, 0), 40);
        let end = Instant::now() + Duration::from_secs(10);
        while read().lines().count() < before + 5 {
            assert!(Instant::now() < end, "{}", read());
            std::thread::sleep(Duration::from_millis(5));
        }
        let requests = read();
        let later: Vec<_> = requests.lines().skip(before).take(5).collect();
        let [seen, paused, since, input, "f 0"] = later[..] else {
            panic!("{later:?}")
        };
        let micros = |line: &str, kind| -> u128 {
            let time = line.strip_prefix(kind).expect("in order");
            time.parse().unwrap()
        };
        assert!(micros(seen, "t ") >= 50_000, "{seen}");
        assert!(micros(paused, "p ") >= away.as_micros(), "{paused}");
        micros(since, "t ");
        assert_eq!(input, "m 1 1");
    }

    #[test]
    fn a_running_widget_gets_a_new_theme_once_and_starts_with_the_current_one() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("requests");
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
        let script = recording_host(&log, "cf");
        let mut widgets = with_worker(Worker::start(limits(), move |_| Ok(script)).unwrap());
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        let themes = || -> Vec<String> {
            let requests = read();
            let colors = requests.lines().filter_map(|line| line.strip_prefix("c "));
            colors.map(str::to_owned).collect()
        };
        let end = Instant::now() + Duration::from_secs(10);
        let mut show = |theme: &Theme, count: usize| {
            for _ in 0..3 {
                widgets.set_theme(theme);
                paint(&mut widgets, (0, 0), 40);
            }
            while themes().len() < count {
                assert!(Instant::now() < end, "{}", read());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        show(&themed([230; 3], [20; 3]), 1);
        assert!(read().starts_with("c 141414"), "before the first frame");
        show(&themed([20; 3], [240; 3]), 2);
        // A terminal that stops telling its colors changes nothing.
        show(&Theme::default(), 2);
        std::thread::sleep(Duration::from_millis(100));
        let themes = themes();
        assert_eq!(themes.len(), 2, "{themes:?}");
        assert!(themes[1].starts_with("f0f0f0") && themes[1].len() == 13 * 6);
    }

    /// Can't draw anything on the CPU. Its scenes are empty and 90 points high.
    const GPU_ONLY: &str = r"while read -r line; do case $line in f*) printf '\3';;
        v*) printf '\2\377\377\377\377\220\137\1\0\0\0\0\0';; esac; done";

    fn finished(script: Script) -> InlineWidgets {
        let prepare = move |_: &CancellationToken| Ok(script);
        let mut widgets = with_worker(Worker::start(limits(), prepare).unwrap());
        paint(&mut widgets, (0, 0), 40);
        settle(&mut widgets, |widgets| {
            widgets.items[0].view.is_some() || widgets.items[0].failure.is_some()
        });
        widgets
    }

    #[test]
    fn an_unanswered_gpu_start_exits_without_another_frame() {
        let (_wake, cancel) = UnixStream::pair().unwrap();
        let mut gpu = Gpu::new(Some(shell("kill -STOP $$")));
        gpu.start(&cancel, Instant::now() + Duration::from_millis(50));
        let GpuState::Starting { ready, .. } = &gpu.state else {
            panic!("GPU did not start");
        };
        // The failure is published only after the stopped child has been reaped.
        assert!(
            ready
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            ready.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(!gpu.finish(false));
        assert!(matches!(gpu.state, GpuState::Off));
    }

    #[test]
    fn a_widget_the_cpu_cannot_draw_moves_to_the_gpu_or_says_why_not() {
        let failure = |widgets: &InlineWidgets| widgets.items[0].failure.clone();
        let directory = tempfile::tempdir().unwrap();
        // Crashes the first time. Then it answers each scene, whose 16-byte request has no
        // line end, with "nothing changed".
        let gpu = r#"PATH=$1; [ -e "$2" ] || { : > "$2"; exit 1; }; printf '\0';
                while [ $(dd bs=1 count=16 2>/dev/null | wc -c) -eq 16 ]; do
                    printf '\0\0\0\0\0'; done"#;
        let mut fixture = script(GPU_ONLY, Some(gpu));
        fixture
            .gpu
            .as_mut()
            .unwrap()
            .0
            .arg(directory.path().join("crashed"));
        let drawn = finished(fixture);
        assert_eq!(failure(&drawn), None);
        assert_eq!(drawn.rows(KEY, 20), 5);
        for (gpu, why) in [
            (None, "it needs a GPU: none is set up"),
            (Some("exit 1"), "it needs a GPU: no usable graphics driver"),
            (
                // Refuses the first scene with an 8-byte text.
                Some(r"printf '\0\1\10\0\0\0too much'; kill -STOP $$"),
                "it needs a GPU: too much",
            ),
        ] {
            assert_eq!(
                failure(&finished(script(GPU_ONLY, gpu))).as_deref(),
                Some(why)
            );
        }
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
        // One point is 20/18 pixels here, so 360 points are 400 pixels.
        let short = area.surface(90.0).unwrap();
        assert_eq!((short.pixels, short.cells.rows), ((400, 100), 5));
        let tall = area.surface(360.0).unwrap();
        assert_eq!((tall.pixels, tall.cells.cols), ((200, 200), 20));
        assert_eq!(tall.width, short.width, "the layout stays the same");
        area.enlarge = true;
        area.limit.cols = 200;
        area.limit.rows = 50;
        let large = area.surface(90.0).unwrap();
        assert_eq!(large.pixels, (2000, 500));
        for height in [0.0, 1e6] {
            let any = area.surface(height).unwrap();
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
        let worker = Worker::start(limits(), |_| bail!("broken")).unwrap();
        widgets.items[1].worker = Some(worker);
        let end = Instant::now() + Duration::from_secs(10);
        while widgets.items[1].failure.is_none() {
            assert!(Instant::now() < end);
            widgets.poll_with_fence(&mut Vec::new(), false);
            std::thread::yield_now();
        }
        assert!(widgets.has_room());
        let running = widgets.items.iter().filter(|item| item.worker.is_some());
        assert_eq!(running.count(), MAX_RUNNING - 1);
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
    fn a_host_resize_never_retargets_queued_pointer_events() {
        let fit = Fit::new((20, 20), HISTORY).unwrap();
        let old = (1, fit);
        let current = (2, fit);
        let mut request = String::new();
        let mut pointer = HostPointer::default();
        pointer.deliver(old, [(old, Input::Down(3, 4))], &mut request);
        pointer.cancel(&mut request);
        pointer.deliver(
            current,
            [
                (old, Input::Up(3, 4)),
                (old, Input::Down(5, 6)),
                (old, Input::Up(5, 6)),
                (current, Input::Down(7, 8)),
                (current, Input::Up(7, 8)),
            ],
            &mut request,
        );
        assert_eq!(
            request,
            format!("d 3 4\nu {} {}\nl\nd 7 8\nu 7 8\n", OUTSIDE.0, OUTSIDE.1)
        );
    }

    #[test]
    fn a_frame_larger_than_its_surface_is_refused() {
        let (_wake, cancel) = UnixStream::pair().unwrap();
        // Two full 2x1 rectangles: 16 bytes for an 8-byte surface.
        let rect = r"\0\0\0\0\0\0\0\0\2\0\0\0\1\0\0\0AAAABBBB";
        let mut host = host(
            &format!(r"printf '\2\0\0\0{rect}{rect}'; kill -STOP $$"),
            &cancel,
        );
        let mut picture = Picture::default();
        let far = Instant::now() + Duration::from_secs(5);
        let error = rectangles(&mut host, (2, 1), &mut picture, far)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "malformed widget reply");
        assert_eq!(picture.pixels, b"AAAABBBB", "the first rectangle was valid");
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
        assert!(sent.len() <= MAX_INPUTS);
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
