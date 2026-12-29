//! The thread that asks one widget for frames, and the one that encodes them.

use crate::{
    area::{Area, Surface},
    process::{Gpu, GpuState, Host, Picture, Program, draw, rectangles, reply},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Condvar, Mutex, PoisonError, mpsc},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::{CancellationToken, DropGuard};

/// Shortest time between two frames of one widget: leaves room above 60 a second.
const FRAME_INTERVAL: Duration = Duration::from_micros(8333);
/// Shortest time between two sizes a script picks, as each one moves the chat around it.
const RESIZE_INTERVAL: Duration = Duration::from_millis(100);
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
/// CPU frames that take longer than this can't come 60 times a second. After this many in
/// a row, the widget moves to the GPU and stays there.
const SLOW_FRAMES: (Duration, u32) = (FRAME_INTERVAL, 8);

/// Pixel bytes a second that all visible widgets share equally. Neither may be zero.
#[derive(Clone, Copy, Debug)]
pub struct PixelBudget {
    /// For widgets drawn on the CPU.
    pub cpu: u64,
    /// For widgets drawn on the GPU, whose pixels cost the CPU far less.
    pub gpu: u64,
}

impl PixelBudget {
    fn of(self, on_gpu: bool) -> u64 {
        if on_gpu { self.gpu } else { self.cpu }
    }
}

/// What all widgets of one client share, across its sessions. Both queues are fair.
pub struct Limits {
    /// Host processes that exist, counted until they are reaped.
    running: Semaphore,
    /// Hosts working on a frame, so many widgets can't take every core.
    drawing: Semaphore,
    pixels: PixelBudget,
}

impl Limits {
    /// Let `running` host processes exist and `drawing` of them work on a frame at once.
    ///
    /// # Panics
    ///
    /// When a pixel budget is zero, as nothing could ever be drawn.
    pub const fn new(running: usize, drawing: usize, pixels: PixelBudget) -> Self {
        assert!(pixels.cpu > 0 && pixels.gpu > 0, "an empty pixel budget");
        Self {
            running: Semaphore::const_new(running),
            drawing: Semaphore::const_new(drawing),
            pixels,
        }
    }
}

/// Off-card position whose release cancels a press.
pub const OUTSIDE: (i32, i32) = (i32::MIN / 2, i32::MIN / 2);

/// One pointer event, in pixels of the surface it is meant for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// The pointer is here.
    Move(i32, i32),
    /// A press starts here.
    Down(i32, i32),
    /// The press ends here.
    Up(i32, i32),
    /// The pointer left the widget.
    Leave,
}

/// The surface an input is meant for: the number of its area, and its size in pixels.
pub type InputTarget = (u64, (u32, u32));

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

/// A script, and the programs that run it and draw it.
pub struct Script {
    /// The checked source of the posted file.
    pub source: String,
    /// Runs the script and draws on the CPU.
    pub host: Program,
    /// Draws what the CPU can't, or not fast enough. Its only argument, if any, is a private
    /// directory for its driver's cache. The run that fills that cache gets `fill` after it.
    pub gpu: Option<Program>,
}

/// Turns changed pixels into what one client shows. Runs on a thread of its own.
///
/// An error ends the widget, and `Worker::take` returns it. So does a panic, in builds where
/// panics unwind.
pub trait Encoder: Send + 'static {
    /// What the client takes and shows.
    type Output: Send + 'static;

    /// Start a new surface, all transparent black.
    fn resize(&mut self, area: Area, surface: Surface) -> Result<()>;

    /// Note that this rectangle changed: left, top, right and bottom, the last two exclusive.
    fn changed(&mut self, rect: [u32; 4]);

    /// Encode what changed since the last call, from the whole surface as RGBA. `None` when
    /// there is nothing to show. The result can still be dropped if its area is outdated.
    fn encode(&mut self, pixels: &[u8]) -> Result<Option<Encoded<Self::Output>>>;
}

/// One encoded change.
pub struct Encoded<T> {
    /// What the client takes.
    pub output: T,
    /// Pixel bytes it counts for in the shared budget.
    pub bytes: usize,
}

/// One change for the client to show.
pub struct Update<T> {
    /// Number of the area it was drawn for.
    pub revision: u64,
    /// What the encoder made.
    pub output: T,
}

/// What a client currently shows of a widget.
#[derive(Clone, Copy)]
pub struct Presentation<'a> {
    /// Where it may draw, numbered so that returning to an old area still starts anew.
    pub area: Option<(u64, Area)>,
    /// Whether any of it is in sight. Without that, it gets no frame requests.
    pub visible: bool,
    /// Visible widgets, this one included, that share the pixel budget. Zero counts as one.
    pub sharing: u32,
    /// Theme colors from `encode_colors`. `None` keeps the ones it has.
    pub colors: Option<&'a Arc<str>>,
}

/// Theme colors as the host reads them: background, card, text, secondary text, separator,
/// hover, press, accent, success, warning, error, second accent and info.
pub fn encode_colors(colors: [[u8; 3]; 13]) -> Arc<str> {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(colors.len() * 6);
    for [r, g, b] in colors {
        write!(encoded, "{r:02x}{g:02x}{b:02x}").expect("writing to a String");
    }
    encoded.into()
}

/// Tells the client that `take` may have something.
struct Ready<'a> {
    stream: &'a UnixStream,
    woken: &'a (dyn Fn() + Sync),
}

impl Ready<'_> {
    fn tell(&self) {
        let mut stream = self.stream;
        let _ = stream.write_all(&[1]);
        (self.woken)();
    }
}

struct Shared<T> {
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
    ready: Option<Result<Update<T>>>,
}

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Self {
            area: None,
            visible: false,
            untold: Untold::default(),
            counted: None,
            sharing: 0,
            stopped: false,
            colors: None,
            inputs: VecDeque::new(),
            ready: None,
        }
    }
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

#[derive(Debug, PartialEq)]
enum Handover {
    Now,
    /// After this time, or once something changes. `None` while the client still has one to
    /// take, which must not be replaced: only it carries its changes.
    Wait(Option<Duration>),
    Outdated,
    Stopped,
}

impl<T> Shared<T> {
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

    /// Whether an update drawn for this area can be handed to the client now. `paced` is when
    /// the pixels of the one before are paid for.
    fn handover(&self, revision: u64, paced: Instant, now: Instant) -> Handover {
        if self.stopped {
            Handover::Stopped
        } else if self.area.is_some_and(|(wanted, _)| wanted != revision) {
            Handover::Outdated
        } else if self.ready.is_some() {
            Handover::Wait(None)
        } else if let Some(left) = paced.checked_duration_since(now) {
            Handover::Wait(Some(left))
        } else {
            Handover::Now
        }
    }

    fn take_time(&mut self, now: Instant) -> Untold {
        self.count(now);
        std::mem::take(&mut self.untold)
    }
}

/// One started widget. Dropping it ends its processes.
pub struct Worker<T> {
    shared: Arc<(Mutex<Shared<T>>, Condvar)>,
    /// Closing it interrupts the worker's reads and writes.
    wake: UnixStream,
    _cancel: DropGuard,
}

impl<T: Send + 'static> Worker<T> {
    /// Prepare the script and run it, both on a new thread that ends with this value.
    /// `prepare` runs once fewer than the allowed number of hosts are left.
    pub fn start(
        limits: &'static Limits,
        encoder: impl Encoder<Output = T>,
        prepare: impl FnOnce(&CancellationToken) -> Result<Script> + Send + 'static,
    ) -> Result<Self> {
        Self::start_waking(limits, encoder, prepare, || {})
    }

    /// `start` for a client that can't wait for `wake_fd`: `woken` is also called each time
    /// `take` may have something. It runs on the widget's threads, so it must not block. The
    /// widget may be gone by the time the client acts on it.
    pub fn start_waking(
        limits: &'static Limits,
        encoder: impl Encoder<Output = T>,
        prepare: impl FnOnce(&CancellationToken) -> Result<Script> + Send + 'static,
        woken: impl Fn() + Send + Sync + 'static,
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
                let place = futures::executor::block_on(admitted(&limits.running, &canceled));
                let Some(permit) = place else { return };
                let ready = Ready {
                    stream: &notify,
                    woken: &woken,
                };
                let result = prepare(&canceled).and_then(|script| {
                    run(script, permit, encoder, (limits, &canceled), &state, &ready)
                });
                if let Err(error) = result {
                    state.0.lock().unwrap().ready = Some(Err(error));
                    ready.tell();
                }
            })?;
        Ok(Self {
            shared,
            wake,
            _cancel: cancel.drop_guard(),
        })
    }

    /// Becomes readable when `take` may have something. `take` clears it even for an update
    /// that stays held, so call `take` again once there is no reason to hold it.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// Tell the widget how it is shown now. Repeating the same changes nothing.
    pub fn present(&self, now: Presentation<'_>) {
        let mut shared = self.shared.0.lock().unwrap();
        let colors = now
            .colors
            .filter(|&colors| shared.colors.as_ref() != Some(colors));
        let wake = shared.visible != now.visible
            || shared.area != now.area
            || now.visible && colors.is_some();
        shared.area = now.area;
        shared.sharing = now.sharing;
        if let Some(colors) = colors {
            shared.colors = Some(Arc::clone(colors));
        }
        if wake {
            shared.show(now.visible, Instant::now());
            drop(shared);
            self.shared.1.notify_all();
        }
    }

    /// Take the next update or the failure that ended the widget, unless there is none or
    /// `hold` wants an update to wait.
    pub fn take(&mut self, hold: impl FnOnce(&Update<T>) -> bool) -> Option<Result<Update<T>>> {
        let mut bytes = [0; 64];
        while matches!(self.wake.read(&mut bytes), Ok(count) if count > 0) {}
        let mut shared = self.shared.0.lock().unwrap();
        if matches!(&shared.ready, Some(Ok(update)) if hold(update)) {
            return None;
        }
        let ready = shared.ready.take()?;
        drop(shared);
        self.shared.1.notify_all();
        Some(ready)
    }

    /// Queue an input, or refuse it. Never refuses a release or a leave.
    pub fn send(&self, target: InputTarget, input: Input) -> bool {
        let (lock, changed) = &*self.shared;
        let mut shared = lock.lock().unwrap();
        let inputs = &mut shared.inputs;
        // Only the latest of successive hover positions for this target matters.
        let replaces = matches!(input, Input::Move(..) | Input::Leave)
            && matches!(
                inputs.back(),
                Some((last, Input::Move(..) | Input::Leave)) if *last == target
            );
        let length = inputs.len() - usize::from(replaces);
        if length >= MAX_INPUTS - 2 && !matches!(input, Input::Up(..) | Input::Leave) {
            return false;
        }
        if replaces {
            inputs.pop_back();
        }
        inputs.push_back((target, input));
        drop(shared);
        changed.notify_all();
        true
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stopped = true;
        // Both the thread that asks for frames and the one that encodes them wait.
        self.shared.1.notify_all();
    }
}

/// Encode pictures in order until the other end is gone or the widget stops.
///
/// Runs beside `run`, so the next frame can be drawn meanwhile. The channel has no room of
/// its own: at most one picture is encoded or waits for the client, and one waits here.
fn encode<E: Encoder>(
    encoder: &mut E,
    pixel_budget: PixelBudget,
    pictures: mpsc::Receiver<Picture>,
    emptied: mpsc::Sender<Picture>,
    (lock, changed): &(Mutex<Shared<E::Output>>, Condvar),
    ready: &Ready<'_>,
) -> Result<()> {
    let mut target: Option<(u32, Vec<u8>)> = None;
    let mut publish_at = Instant::now();
    'pictures: for mut picture in pictures {
        let budget = pixel_budget.of(picture.on_gpu);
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
        if let Some((area, surface)) = picture.surface.take() {
            encoder.resize(area, surface)?;
            let (width, height) = surface.pixels;
            let pixels = vec![0; width as usize * height as usize * 4];
            target = Some((width, pixels));
        }
        let (width, pixels) = target.as_mut().context("widget size")?;
        let mut rest = &picture.pixels[..];
        for &[x0, y0, x1, y1] in &picture.rects {
            for y in y0..y1 {
                let row = y as usize * *width as usize;
                let row = (row + x0 as usize) * 4..(row + x1 as usize) * 4;
                let (new, left) = rest.split_at(row.len());
                pixels[row].copy_from_slice(new);
                rest = left;
            }
            encoder.changed([x0, y0, x1, y1]);
        }
        // Its memory is used again, if anyone still wants it.
        let _ = emptied.send(picture);
        let Some(Encoded { output, bytes }) = encoder.encode(pixels)? else {
            continue;
        };
        let mut shared = lock.lock().unwrap();
        loop {
            match shared.handover(revision, publish_at, Instant::now()) {
                Handover::Now => break,
                Handover::Wait(None) => shared = changed.wait(shared).unwrap(),
                Handover::Wait(Some(left)) => {
                    shared = changed.wait_timeout(shared, left).unwrap().0;
                }
                Handover::Outdated => continue 'pictures,
                Handover::Stopped => return Ok(()),
            }
        }
        publish_at = Instant::now() + share(bytes as u64, shared.sharing, budget);
        shared.ready = Some(Ok(Update { revision, output }));
        drop(shared);
        ready.tell();
    }
    Ok(())
}

fn run<E: Encoder>(
    script: Script,
    permit: SemaphorePermit<'static>,
    mut encoder: E,
    limits: (&Limits, &CancellationToken),
    state: &(Mutex<Shared<E::Output>>, Condvar),
    ready: &Ready<'_>,
) -> Result<()> {
    // When one thread ends, the other may be waiting for it, for a change or for its turn to
    // draw. This also runs during a panic, so it must not panic itself.
    let stop = || {
        let mut shared = state.0.lock().unwrap_or_else(PoisonError::into_inner);
        shared.stopped = true;
        drop(shared);
        state.1.notify_all();
        limits.1.cancel();
    };
    std::thread::scope(|scope| {
        let (send, pictures) = mpsc::sync_channel(0);
        let (emptied, reuse) = mpsc::channel();
        let budget = limits.0.pixels;
        let encoder = std::thread::Builder::new()
            .name("inline-encoder".into())
            .spawn_scoped(scope, move || {
                let _stop = OnDrop(stop);
                encode(&mut encoder, budget, pictures, emptied, state, ready)
            })?;
        // Ends the encoder by dropping its channel.
        let result = produce(script, permit, limits, (send, reuse), state, ready.stream);
        if result.is_err() {
            // A failed producer has no more deltas to preserve behind a terminal fence.
            stop();
        }
        let encoded = encoder.join();
        encoded
            .unwrap_or_else(|_| Err(anyhow!("its encoder panicked")))
            .and(result)
    })
}

/// Calls this when dropped, so also during a panic.
struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Wait for a place, unless canceled. A place that comes free at the same moment as the
/// cancellation isn't taken.
async fn admitted<'a>(
    places: &'a Semaphore,
    canceled: &CancellationToken,
) -> Option<SemaphorePermit<'a>> {
    let place = canceled.run_until_cancelled(places.acquire()).await?;
    place.ok().filter(|_| !canceled.is_cancelled())
}

/// Time that this many pixel bytes are worth in the share of one of `sharing` widgets.
fn share(bytes: u64, sharing: u32, budget: u64) -> Duration {
    let bytes = bytes.saturating_mul(sharing.max(1).into());
    Duration::from_micros(bytes.saturating_mul(1_000_000) / budget)
}

/// Rest between the starts of two frames: at least as long as this one kept a core busy, and
/// as its pixels are worth, so a busy widget can't fill a core or the terminal.
fn rest(busy: Duration, share: Duration) -> Duration {
    FRAME_INTERVAL.max(busy * 2).max(share)
}

/// Ask for frames and pass them on, until the widget stops.
fn produce<T>(
    Script {
        source,
        host: program,
        gpu,
    }: Script,
    permit: SemaphorePermit<'static>,
    (limits, canceled): (&Limits, &CancellationToken),
    (encoder, reuse): (mpsc::SyncSender<Picture>, mpsc::Receiver<Picture>),
    state: &(Mutex<Shared<T>>, Condvar),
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
    let mut target: Option<Surface> = None;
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
        let Some(turn) = futures::executor::block_on(admitted(&limits.drawing, canceled)) else {
            return Ok(());
        };
        let (now, sharing, time, recolor);
        {
            let mut shared = lock.lock().unwrap();
            if shared.stopped {
                return Ok(());
            }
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
            sharing = shared.sharing;
            recolor = shared.colors != colors;
            if recolor {
                colors.clone_from(&shared.colors);
            }
            std::mem::swap(&mut inputs, &mut shared.inputs);
        }
        let (revision, wanted) = area.expect("sized");
        let surface = wanted
            .surface(height.unwrap_or(wanted.measure))
            .context("widget size")?;
        let starting = start.is_some();
        if let Some((mut program, permit)) = start.take() {
            host = Some(Host::start(&mut program, Some(permit), notify)?);
            // Its clock starts now, not when it was asked for.
            lock.lock().unwrap().counted = Some(Instant::now());
        }
        let host = host.as_mut().expect("started");
        let resized = target.is_none_or(|target| target != surface);
        let promoting = matches!(&gpu.state, GpuState::Starting { .. });
        let on_gpu = gpu.finish(false);
        whole |= promoting && on_gpu;
        let fresh = moved || resized && now >= resizable || whole && !on_gpu;
        unseen |= fresh;
        if fresh {
            resizable = now + RESIZE_INTERVAL;
            let (width, height) = surface.pixels;
            if moved || resized {
                // A gesture belongs to the old layout, even if its release is still queued.
                pointer.cancel(&mut request);
            }
            target = Some(surface);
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
        let surface = target.expect("sized");
        pointer.deliver((revision, surface.pixels), inputs.drain(..), &mut request);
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
        let share = share(reply.bytes, sharing, limits.pixels.of(on_gpu));
        let busy = scripted.unwrap_or_else(|| now.elapsed());
        ready = now + rest(busy, share);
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
        picture.surface = std::mem::take(&mut unseen).then_some((wanted, surface));
        picture.revision = revision;
        picture.on_gpu = on_gpu;
        if encoder.send(picture).is_err() {
            // It stopped, or failed and says so itself.
            return Ok(());
        }
        picture = reuse.try_recv().unwrap_or_default();
    }
}

#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing;

#[cfg(test)]
mod tests;
