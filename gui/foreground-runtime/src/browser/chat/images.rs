//! Authorized chat image loading, bounded cache and viewer/preview projection.
//!
//! Transport authorization stays in the shared foreground transport: thumbnails
//! use [`read_attachment_preview`] and full images use the bounded original
//! transfer helper. Decode, validation and pixel conversion run on dedicated
//! workers; Slint images are only constructed on the event thread.

use super::super::{Page, PaneBrowser};
use crate::EndpointRequest;
use bkpr_foreground_transport::{
    AttachmentId, ChannelEntry, PaneCatalog, download_attachment_with_progress,
    read_attachment_preview,
};
use bkpr_mobile_preview::{ChatImageState, ChatImages, ChatPreview};
use bkpr_protocol::{PixelFormat, image_source::decode_png_rgba};
use slint::{
    ComponentHandle as _, Image, Model as _, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    io::{Read, Seek, SeekFrom},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIMENSION: u32 = 4096;
const MAX_DECODED_BYTES: usize = 48 * 1024 * 1024;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_PENDING_JOBS: usize = 4;
const THUMBNAIL_DEADLINE: Duration = Duration::from_secs(30);
const FULL_DEADLINE: Duration = Duration::from_secs(120);
const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);
static NEXT_PROJECTION: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1);

/// Channel- and post-scoped image identity. Keys never cross an immutable post.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    post: String,
    attachment: String,
    full: bool,
}

impl Key {
    fn new(post: &str, attachment: &str, full: bool) -> Self {
        Self {
            post: post.to_owned(),
            attachment: attachment.to_owned(),
            full,
        }
    }

    fn full(post: &str, attachment: &str) -> Self {
        Self::new(post, attachment, true)
    }

    fn lane(&self) -> usize {
        usize::from(self.full)
    }
}

#[derive(Clone)]
struct ImageTarget {
    endpoint: Arc<EndpointRequest>,
    panes: Arc<PaneCatalog>,
    channel: ChannelEntry,
    post: String,
    attachment: String,
    name: String,
    description: String,
    byte_len: u64,
}

impl ImageTarget {
    fn title(&self) -> String {
        self.name.clone()
    }

    fn fallback(&self) -> String {
        if self.description.is_empty() {
            self.name.clone()
        } else {
            self.description.clone()
        }
    }
}

struct Pixels {
    pixels: SharedPixelBuffer<Rgba8Pixel>,
    bytes: usize,
}

enum Loaded {
    Pixels(Pixels),
    Empty,
}

struct LoadError {
    status: String,
    permanent: bool,
}

impl LoadError {
    fn permanent(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            permanent: true,
        }
    }

    fn transient(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            permanent: false,
        }
    }
}

type ImageFuture = Pin<Box<dyn Future<Output = Result<Loaded, LoadError>>>>;
type ImageOp = Box<dyn FnOnce() -> ImageFuture + Send>;
type ImageOutcome = Result<Loaded, LoadError>;
type ProjectedOutcome = Result<Option<(Image, usize)>, LoadError>;

fn empty_image_state() -> ChatImageState {
    ChatImageState {
        image: Image::default(),
        available: false,
        busy: false,
        failed: false,
        status: "".into(),
    }
}

fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn source_limit_status(bytes: u64) -> Option<String> {
    if bytes == 0 {
        return Some("Original image is empty; use Save file instead.".into());
    }
    (bytes > MAX_SOURCE_BYTES).then(|| {
        format!(
            "Original image is {}, above the {} MiB preview limit; use Save file instead.",
            human_bytes(bytes),
            MAX_SOURCE_BYTES / (1024 * 1024)
        )
    })
}

fn decode_original_png(bytes: &[u8]) -> Result<Loaded, LoadError> {
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Err(LoadError::permanent(format!(
            "Original image is above the {} MiB preview limit; use Save file instead.",
            MAX_SOURCE_BYTES / (1024 * 1024)
        )));
    }
    let header = bytes
        .strip_prefix(PNG_HEADER)
        .and_then(|header| header.get(..8))
        .ok_or_else(|| LoadError::permanent("Original attachment is not a PNG image."))?;
    let width = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let height = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
        return Err(LoadError::permanent(format!(
            "Image is {width}×{height}, above the {MAX_DIMENSION} px preview limit; use Save file instead."
        )));
    }
    let decoded_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| LoadError::permanent("Image dimensions overflow; use Save file instead."))?;
    if decoded_len > MAX_DECODED_BYTES {
        return Err(LoadError::permanent(format!(
            "Image decode needs {}, above the {} MiB preview limit; use Save file instead.",
            human_bytes(decoded_len as u64),
            MAX_DECODED_BYTES / (1024 * 1024)
        )));
    }
    let rgba = decode_png_rgba(bytes, width, height, PixelFormat::Rgba, decoded_len)
        .map_err(|error| LoadError::permanent(format!("Could not decode PNG image: {error:#}")))?;
    let pixels = SharedPixelBuffer::clone_from_slice(&rgba, width, height);
    drop(rgba);
    Ok(Loaded::Pixels(Pixels {
        pixels,
        bytes: decoded_len,
    }))
}

#[derive(Clone)]
struct Cancellation(Arc<watch::Sender<bool>>);

impl Cancellation {
    fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self(Arc::new(sender))
    }

    fn cancel(&self) {
        self.0.send_replace(true);
    }

    fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
    }
}

struct Job {
    cancel: Cancellation,
    op: ImageOp,
    result: oneshot::Sender<ImageOutcome>,
    explicit: bool,
}

struct Running {
    cancel: Cancellation,
    explicit: bool,
}

struct QueueState {
    jobs: VecDeque<Job>,
    running: Option<Running>,
    closed: bool,
}

struct LaneShared {
    state: Mutex<QueueState>,
    ready: Condvar,
    capacity: usize,
}

impl LaneShared {
    fn close(&self) {
        let mut state = self.state.lock().expect("chat image queue");
        state.closed = true;
        if let Some(running) = state.running.take() {
            running.cancel.cancel();
        }
        state.jobs.clear();
        self.ready.notify_all();
    }
}

struct Lane {
    shared: Arc<LaneShared>,
    _thread: JoinHandle<()>,
}

impl Lane {
    fn start(name: &'static str) -> std::io::Result<Self> {
        let shared = Arc::new(LaneShared {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                running: None,
                closed: false,
            }),
            ready: Condvar::new(),
            capacity: MAX_PENDING_JOBS,
        });
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || lane_loop(worker))?;
        Ok(Self {
            shared,
            _thread: thread,
        })
    }

    fn push(&self, job: Job) -> Result<(), Job> {
        let mut dropped = Vec::new();
        let result = {
            let mut state = self.shared.state.lock().expect("chat image queue");
            state.jobs.retain(|queued| !queued.cancel.is_cancelled());
            if state.closed {
                Err(job)
            } else if job.explicit {
                if let Some(running) = &state.running
                    && !running.explicit
                {
                    running.cancel.cancel();
                }
                while state.jobs.len() >= self.shared.capacity {
                    let Some(index) = state.jobs.iter().rposition(|queued| !queued.explicit) else {
                        break;
                    };
                    if let Some(removed) = state.jobs.remove(index) {
                        removed.cancel.cancel();
                        dropped.push(removed);
                    }
                }
                if state.jobs.len() >= self.shared.capacity {
                    Err(job)
                } else {
                    state.jobs.push_front(job);
                    self.shared.ready.notify_one();
                    Ok(())
                }
            } else if state.jobs.len() >= self.shared.capacity {
                Err(job)
            } else {
                state.jobs.push_back(job);
                self.shared.ready.notify_one();
                Ok(())
            }
        };
        drop(dropped);
        result
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.shared.close();
    }
}

fn lane_loop(shared: Arc<LaneShared>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        shared.close();
        return;
    };
    loop {
        let job = {
            let mut state = shared.state.lock().expect("chat image queue");
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    state.running = Some(Running {
                        cancel: job.cancel.clone(),
                        explicit: job.explicit,
                    });
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = shared.ready.wait(state).expect("chat image queue wait");
            }
        };
        let Some(job) = job else { break };
        let Job {
            cancel, op, result, ..
        } = job;
        if cancel.is_cancelled() {
            shared.state.lock().expect("chat image queue").running = None;
            continue;
        }
        let future = op();
        let outcome = runtime.block_on(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(LoadError::transient("Image load cancelled.")),
                outcome = future => outcome,
            }
        });
        let _ = result.send(outcome);
        shared.state.lock().expect("chat image queue").running = None;
    }
}

#[derive(Clone)]
struct StartRequest {
    key: Key,
    attempt: u64,
    cancel: Cancellation,
    explicit: bool,
}

enum State {
    Idle,
    Loading { attempt: u64, cancel: Cancellation },
    Ready { image: Image, bytes: usize },
    Empty,
    Failed { status: String, permanent: bool },
}

struct Slot {
    state: State,
    visible: HashSet<i32>,
    last_used: u64,
}

struct InFlight {
    key: Key,
    attempt: u64,
}

#[derive(Default)]
struct Store {
    slots: HashMap<Key, Slot>,
    preview: Option<Key>,
    viewer: Option<Key>,
    tick: u64,
    total_bytes: usize,
    ready_count: usize,
    visit: i32,
    dirty: Vec<Key>,
    in_flight: [Option<InFlight>; 2],
}

impl Drop for Store {
    fn drop(&mut self) {
        for slot in self.slots.values() {
            if let State::Loading { cancel, .. } = &slot.state {
                cancel.cancel();
            }
        }
    }
}

impl Store {
    fn state(&self, key: &Key) -> ChatImageState {
        match self.slots.get(key).map(|slot| &slot.state) {
            Some(State::Ready { image, .. }) => ChatImageState {
                image: image.clone(),
                available: true,
                busy: false,
                failed: false,
                status: "".into(),
            },
            Some(State::Loading { .. }) => ChatImageState {
                busy: true,
                ..empty_image_state()
            },
            Some(State::Failed { status, .. }) => ChatImageState {
                failed: true,
                status: status.as_str().into(),
                ..empty_image_state()
            },
            _ => empty_image_state(),
        }
    }

    fn roles_explicit(&self, key: &Key) -> bool {
        self.preview.as_ref() == Some(key) || self.viewer.as_ref() == Some(key)
    }

    fn wanted(&self, key: &Key) -> bool {
        self.roles_explicit(key)
            || self
                .slots
                .get(key)
                .is_some_and(|slot| !slot.visible.is_empty())
    }

    fn pinned(&self, key: &Key) -> bool {
        self.wanted(key)
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn mark(&mut self, key: &Key) {
        if !self.dirty.iter().any(|dirty| dirty == key) {
            self.dirty.push(key.clone());
        }
    }

    fn take_updates(&mut self) -> Vec<(Key, ChatImageState)> {
        std::mem::take(&mut self.dirty)
            .into_iter()
            .map(|key| {
                let state = self.state(&key);
                (key, state)
            })
            .collect()
    }

    fn remove_slot(&mut self, key: &Key) -> bool {
        let Some(slot) = self.slots.remove(key) else {
            return false;
        };
        match slot.state {
            State::Ready { bytes, .. } => {
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
                self.ready_count = self.ready_count.saturating_sub(1);
            }
            State::Loading { cancel, attempt } => {
                cancel.cancel();
                let lane = key.lane();
                if self.in_flight[lane]
                    .as_ref()
                    .is_some_and(|running| running.key == *key && running.attempt == attempt)
                {
                    self.in_flight[lane] = None;
                }
            }
            State::Idle | State::Empty | State::Failed { .. } => {}
        }
        self.mark(key);
        true
    }

    fn cancel_loading_to_idle(&mut self, key: &Key) -> bool {
        let changed = if let Some(slot) = self.slots.get_mut(key) {
            if matches!(&slot.state, State::Loading { .. }) {
                let State::Loading { cancel, .. } = std::mem::replace(&mut slot.state, State::Idle)
                else {
                    unreachable!();
                };
                cancel.cancel();
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            let lane = key.lane();
            if self.in_flight[lane]
                .as_ref()
                .is_some_and(|running| running.key == *key)
            {
                self.in_flight[lane] = None;
            }
            self.mark(key);
        }
        changed
    }

    fn evict_slot(&mut self, keep: &Key, stage: u8) -> bool {
        let mut victim: Option<(u64, Key)> = None;
        for (key, slot) in &self.slots {
            if key == keep {
                continue;
            }
            let ready = matches!(&slot.state, State::Ready { .. });
            let loading = matches!(&slot.state, State::Loading { .. });
            let pinned = self.pinned(key);
            let matches_stage = match stage {
                0 => !ready && !loading && !pinned,
                1 => ready && !pinned,
                2 => !ready && !loading,
                3 => ready,
                _ => false,
            };
            if !matches_stage {
                continue;
            }
            let candidate = (slot.last_used, key.clone());
            if victim.as_ref().is_none_or(|current| {
                candidate.0 < current.0
                    || (candidate.0 == current.0 && candidate.1.post < current.1.post)
                    || (candidate.0 == current.0
                        && candidate.1.post == current.1.post
                        && candidate.1.attachment < current.1.attachment)
            }) {
                victim = Some(candidate);
            }
        }
        let Some((_, victim)) = victim else {
            return false;
        };
        self.remove_slot(&victim)
    }

    fn ensure_slot_capacity(&mut self, keep: &Key) -> bool {
        while self.slots.len() >= MAX_CACHE_ENTRIES {
            let mut evicted = false;
            for stage in 0..=3 {
                if self.evict_slot(keep, stage) {
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                return false;
            }
        }
        true
    }

    fn enforce_slot_bound(&mut self, keep: &Key) {
        while self.slots.len() > MAX_CACHE_ENTRIES {
            let mut evicted = false;
            for stage in 0..=3 {
                if self.evict_slot(keep, stage) {
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                break;
            }
        }
    }

    fn evict_ready(&mut self, keep: &Key) {
        while self.total_bytes > MAX_CACHE_BYTES || self.ready_count > MAX_CACHE_ENTRIES {
            if !self.evict_slot(keep, 1) {
                break;
            }
        }
    }

    fn ensure_slot(&mut self, key: &Key) -> bool {
        if self.slots.contains_key(key) {
            return true;
        }
        if !self.ensure_slot_capacity(key) {
            return false;
        }
        let tick = self.next_tick();
        self.slots.insert(
            key.clone(),
            Slot {
                state: State::Idle,
                visible: HashSet::new(),
                last_used: tick,
            },
        );
        self.mark(key);
        true
    }

    fn begin_request(&mut self, key: &Key) -> Option<StartRequest> {
        let lane = key.lane();
        if self.in_flight[lane].is_some() {
            return None;
        }
        let can_start = self
            .slots
            .get(key)
            .is_some_and(|slot| matches!(slot.state, State::Idle));
        if !can_start {
            return None;
        }
        let attempt = NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let cancel = Cancellation::new();
        let explicit = self.roles_explicit(key);
        let tick = self.next_tick();
        let slot = self.slots.get_mut(key)?;
        slot.state = State::Loading {
            attempt,
            cancel: cancel.clone(),
        };
        slot.last_used = tick;
        self.in_flight[lane] = Some(InFlight {
            key: key.clone(),
            attempt,
        });
        self.mark(key);
        Some(StartRequest {
            key: key.clone(),
            attempt,
            cancel,
            explicit,
        })
    }

    fn pump(&mut self) -> Vec<StartRequest> {
        let mut requests = Vec::new();
        for full in [true, false] {
            let lane = usize::from(full);
            if self.in_flight[lane].is_some() {
                continue;
            }
            let mut chosen: Option<(u8, u64, Key)> = None;
            for (key, slot) in &self.slots {
                if key.full != full {
                    continue;
                }
                if !matches!(slot.state, State::Idle) || !self.wanted(key) {
                    continue;
                }
                let priority = if self.roles_explicit(key) { 0 } else { 1 };
                let candidate = (priority, slot.last_used, key.clone());
                let better = match &chosen {
                    None => true,
                    Some(current) => {
                        candidate.0 < current.0
                            || (candidate.0 == current.0 && candidate.1 < current.1)
                            || (candidate.0 == current.0
                                && candidate.1 == current.1
                                && (candidate.2.post < current.2.post
                                    || (candidate.2.post == current.2.post
                                        && candidate.2.attachment < current.2.attachment)))
                    }
                };
                if better {
                    chosen = Some(candidate);
                }
            }
            if let Some((_, _, key)) = chosen
                && let Some(request) = self.begin_request(&key)
            {
                requests.push(request);
            }
        }
        requests
    }

    fn cancel_current_lane_background(&mut self, lane: usize) {
        let Some(inflight) = self.in_flight[lane].take() else {
            return;
        };
        if self.roles_explicit(&inflight.key) {
            self.in_flight[lane] = Some(inflight);
            return;
        }
        self.cancel_loading_to_idle(&inflight.key);
        self.in_flight[lane] = None;
    }

    fn cancel_if_unwanted(&mut self, key: &Key) -> bool {
        if self.wanted(key) {
            return false;
        }
        let remove = self
            .slots
            .get(key)
            .is_some_and(|slot| matches!(&slot.state, State::Loading { .. } | State::Idle));
        remove && self.remove_slot(key)
    }

    fn retry_transient(&mut self, key: &Key) {
        if let Some(slot) = self.slots.get_mut(key)
            && matches!(
                slot.state,
                State::Failed {
                    permanent: false,
                    ..
                }
            )
        {
            slot.state = State::Idle;
            self.mark(key);
        }
    }

    fn set_visible(
        &mut self,
        key: &Key,
        occurrence: i32,
        visible: bool,
        visit: i32,
    ) -> Vec<StartRequest> {
        if visit != self.visit {
            return Vec::new();
        }
        if visible {
            let was_wanted = self.wanted(key);
            if !self.slots.contains_key(key) && !self.ensure_slot(key) {
                return Vec::new();
            }
            if let Some(slot) = self.slots.get_mut(key) {
                slot.visible.insert(occurrence);
            }
            if !was_wanted {
                self.retry_transient(key);
            }
        } else {
            let explicit = self.roles_explicit(key);
            let remove = if let Some(slot) = self.slots.get_mut(key) {
                slot.visible.remove(&occurrence);
                slot.visible.is_empty()
                    && !explicit
                    && matches!(&slot.state, State::Loading { .. } | State::Idle)
            } else {
                false
            };
            if remove {
                self.remove_slot(key);
            }
        }
        self.pump()
    }

    fn set_preview(&mut self, key: Option<Key>) -> Vec<StartRequest> {
        self.change_preview(key, true)
    }

    fn clear_preview_pin(&mut self) {
        let _ = self.change_preview(None, false);
    }

    fn change_preview(&mut self, key: Option<Key>, pump: bool) -> Vec<StartRequest> {
        let old = self.preview.take();
        if old == key {
            self.preview = old;
            return Vec::new();
        }
        self.preview = key.clone();
        if let Some(old_key) = old {
            self.cancel_if_unwanted(&old_key);
        }
        if let Some(key) = &key {
            if !self.ensure_slot(key) {
                self.preview = None;
                return if pump { self.pump() } else { Vec::new() };
            }
            self.retry_transient(key);
            self.cancel_current_lane_background(key.lane());
        }
        if pump { self.pump() } else { Vec::new() }
    }

    fn set_viewer(&mut self, key: Option<Key>) -> Vec<StartRequest> {
        let old = self.viewer.take();
        if old == key {
            self.viewer = old;
            return Vec::new();
        }
        self.viewer = key.clone();
        if let Some(old_key) = old {
            self.cancel_if_unwanted(&old_key);
        }
        if let Some(key) = &key {
            if !self.ensure_slot(key) {
                self.viewer = None;
                return self.pump();
            }
            self.retry_transient(key);
            self.cancel_current_lane_background(key.lane());
        }
        self.pump()
    }

    fn fence_views(&mut self) -> bool {
        self.visit = self.visit.wrapping_add(1);
        let keys: Vec<Key> = self.slots.keys().cloned().collect();
        let mut changed = false;
        for key in keys {
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.visible.clear();
            }
            if !self.roles_explicit(&key) {
                changed |= self.cancel_loading_to_idle(&key);
            }
        }
        changed
    }

    fn pause_loading(&mut self) -> bool {
        self.visit = self.visit.wrapping_add(1);
        let keys: Vec<Key> = self.slots.keys().cloned().collect();
        let mut changed = false;
        for key in keys {
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.visible.clear();
            }
            changed |= self.cancel_loading_to_idle(&key);
        }
        for lane in &mut self.in_flight {
            *lane = None;
        }
        changed
    }

    fn retain(&mut self) -> bool {
        let changed = self.preview.is_some() || self.viewer.is_some();
        self.preview = None;
        self.viewer = None;
        changed | self.pause_loading()
    }

    fn start_wanted(&mut self) -> Vec<StartRequest> {
        self.pump()
    }

    fn abort_request(&mut self, request: &StartRequest) -> Vec<StartRequest> {
        let matches = self.slots.get(&request.key).is_some_and(|slot| {
            matches!(&slot.state, State::Loading { attempt, .. } if *attempt == request.attempt)
        });
        if matches {
            self.remove_slot(&request.key);
        }
        self.pump()
    }

    fn clear(&mut self) -> bool {
        let changed = !self.slots.is_empty()
            || self.preview.is_some()
            || self.viewer.is_some()
            || self.total_bytes != 0
            || self.ready_count != 0;
        for (_, slot) in self.slots.drain() {
            if let State::Loading { cancel, .. } = slot.state {
                cancel.cancel();
            }
        }
        self.preview = None;
        self.viewer = None;
        self.total_bytes = 0;
        self.ready_count = 0;
        self.in_flight = [None, None];
        self.dirty.clear();
        self.visit = self.visit.wrapping_add(1);
        changed
    }

    fn finish(
        &mut self,
        key: &Key,
        attempt: u64,
        outcome: ProjectedOutcome,
    ) -> (bool, Vec<StartRequest>) {
        let lane = key.lane();
        if self.in_flight[lane]
            .as_ref()
            .is_some_and(|running| running.key == *key && running.attempt == attempt)
        {
            self.in_flight[lane] = None;
        }
        let matches = self.slots.get(key).is_some_and(|slot| {
            matches!(&slot.state, State::Loading { attempt: running, .. } if *running == attempt)
        });
        if matches {
            match outcome {
                Ok(Some((image, bytes))) => {
                    let tick = self.next_tick();
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                    self.ready_count += 1;
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.last_used = tick;
                        slot.state = State::Ready { image, bytes };
                    }
                    self.mark(key);
                    self.evict_ready(key);
                    if self.total_bytes > MAX_CACHE_BYTES || self.ready_count > MAX_CACHE_ENTRIES {
                        let rejected = if let Some(slot) = self.slots.get_mut(key) {
                            if let State::Ready { bytes, .. } = std::mem::replace(
                                &mut slot.state,
                                State::Failed {
                                    status:
                                        "Image memory is full; close another image and try again."
                                            .into(),
                                    permanent: false,
                                },
                            ) {
                                Some(bytes)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(bytes) = rejected {
                            self.total_bytes = self.total_bytes.saturating_sub(bytes);
                            self.ready_count = self.ready_count.saturating_sub(1);
                        }
                        self.mark(key);
                    }
                }
                Ok(None) => {
                    let tick = self.next_tick();
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.last_used = tick;
                        slot.state = State::Empty;
                    }
                    self.mark(key);
                }
                Err(error) => {
                    let tick = self.next_tick();
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.last_used = tick;
                        slot.state = State::Failed {
                            status: error.status,
                            permanent: error.permanent,
                        };
                    }
                    self.mark(key);
                }
            }
        }
        self.enforce_slot_bound(key);
        (matches, self.pump())
    }
}

fn full_operation(target: ImageTarget) -> ImageOp {
    Box::new(move || {
        Box::pin(async move {
            let file = tempfile::tempfile().map_err(|error| {
                LoadError::transient(format!("Could not prepare image file: {error}"))
            })?;
            let downloaded = download_attachment_with_progress(
                &target.endpoint.config,
                &target.endpoint.pin,
                &target.endpoint.identity,
                &target.panes.session,
                &target.channel,
                AttachmentId(target.attachment.clone()),
                file,
                FULL_DEADLINE,
                MAX_SOURCE_BYTES,
                |_, _| {},
            )
            .await
            .map_err(|error| LoadError::transient(format!("Could not load image: {error:#}")))?;
            if !downloaded.mime_type.eq_ignore_ascii_case("image/png") {
                return Err(LoadError::permanent(
                    "Original attachment is not a PNG image.",
                ));
            }
            let mut file = downloaded.file;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| LoadError::transient(format!("Could not read image: {error}")))?;
            let mut bytes = Vec::new();
            file.take(MAX_SOURCE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| LoadError::transient(format!("Could not read image: {error}")))?;
            decode_original_png(&bytes)
        })
    })
}

fn thumbnail_operation(target: ImageTarget) -> ImageOp {
    Box::new(move || {
        Box::pin(async move {
            let preview = read_attachment_preview(
                &target.endpoint.config,
                &target.endpoint.pin,
                &target.endpoint.identity,
                &target.panes.session,
                &target.channel,
                AttachmentId(target.attachment.clone()),
                THUMBNAIL_DEADLINE,
            )
            .await
            .map_err(|error| {
                LoadError::transient(format!("Could not load thumbnail: {error:#}"))
            })?;
            let Some(preview) = preview else {
                return Ok(Loaded::Empty);
            };
            let expected = preview.width as usize * preview.height as usize * 4;
            if expected == 0 || preview.rgba.len() != expected {
                return Err(LoadError::permanent("Thumbnail data was invalid."));
            }
            let pixels =
                SharedPixelBuffer::clone_from_slice(&preview.rgba, preview.width, preview.height);
            Ok(Loaded::Pixels(Pixels {
                pixels,
                bytes: expected,
            }))
        })
    })
}

/// Per-channel image cache and workers. Dropped with the active or retained chat visit.
pub(super) struct Images {
    store: RefCell<Store>,
    model: Rc<VecModel<ChatImageState>>,
    rows: RefCell<HashMap<Key, usize>>,
    thumb: RefCell<Option<Lane>>,
    full: RefCell<Option<Lane>>,
}

impl Default for Images {
    fn default() -> Self {
        Self {
            store: RefCell::new(Store::default()),
            model: Rc::new(VecModel::from(Vec::new())),
            rows: RefCell::new(HashMap::new()),
            thumb: RefCell::new(None),
            full: RefCell::new(None),
        }
    }
}

impl Images {
    pub(super) fn resolve(&self, post: &str, attachment: &str, full: bool) -> i32 {
        let key = Key::new(post, attachment, full);
        if let Some(&index) = self.rows.borrow().get(&key) {
            return i32::try_from(index).unwrap_or(-1);
        }
        let state = self.store.borrow().state(&key);
        let index = self.model.row_count();
        self.model.push(state);
        self.rows.borrow_mut().insert(key, index);
        i32::try_from(index).unwrap_or(-1)
    }

    pub(super) fn model(&self) -> ModelRc<ChatImageState> {
        ModelRc::new(self.model.clone())
    }

    pub(super) fn visit(&self) -> i32 {
        self.store.borrow().visit
    }

    fn flush(&self) {
        let updates = self.store.borrow_mut().take_updates();
        if updates.is_empty() {
            return;
        }
        let rows = self.rows.borrow();
        for (key, state) in updates {
            if let Some(&index) = rows.get(&key) {
                self.model.set_row_data(index, state);
            }
        }
    }

    fn state(&self, key: &Key) -> ChatImageState {
        self.store.borrow().state(key)
    }

    fn set_visible(
        &self,
        key: Key,
        occurrence: i32,
        visible: bool,
        visit: i32,
    ) -> Vec<StartRequest> {
        let requests = self
            .store
            .borrow_mut()
            .set_visible(&key, occurrence, visible, visit);
        self.flush();
        requests
    }

    fn set_preview(&self, key: Option<Key>) -> Vec<StartRequest> {
        let requests = self.store.borrow_mut().set_preview(key);
        self.flush();
        requests
    }

    pub(super) fn clear_preview_pin(&self) {
        self.store.borrow_mut().clear_preview_pin();
        self.flush();
    }

    fn set_viewer(&self, key: Option<Key>) -> Vec<StartRequest> {
        let requests = self.store.borrow_mut().set_viewer(key);
        self.flush();
        requests
    }

    fn fence_views(&self) {
        self.store.borrow_mut().fence_views();
        self.flush();
    }

    pub(super) fn pause_loading(&self) -> bool {
        let changed = self.store.borrow_mut().pause_loading();
        self.flush();
        changed
    }

    pub(super) fn retain(&self) -> bool {
        let changed = self.store.borrow_mut().retain();
        self.flush();
        changed
    }

    fn start_wanted(&self) -> Vec<StartRequest> {
        let requests = self.store.borrow_mut().start_wanted();
        self.flush();
        requests
    }

    fn abort_request(&self, request: &StartRequest) -> Vec<StartRequest> {
        let requests = self.store.borrow_mut().abort_request(request);
        self.flush();
        requests
    }

    pub(super) fn clear(&self) -> bool {
        let changed = self.store.borrow_mut().clear();
        self.reset_projection();
        changed
    }

    fn reset_projection(&self) {
        self.rows.borrow_mut().clear();
        self.model.set_vec(Vec::<ChatImageState>::new());
    }

    fn finish(
        &self,
        key: &Key,
        attempt: u64,
        outcome: ProjectedOutcome,
    ) -> (Option<ChatImageState>, Vec<StartRequest>) {
        let (applied, requests) = self.store.borrow_mut().finish(key, attempt, outcome);
        self.flush();
        let state = applied.then(|| self.state(key));
        (state, requests)
    }

    fn submit(
        &self,
        request: StartRequest,
        op: ImageOp,
        result: oneshot::Sender<ImageOutcome>,
    ) -> bool {
        let job = Job {
            cancel: request.cancel,
            op,
            result,
            explicit: request.explicit,
        };
        let lane_cell = if request.key.full {
            &self.full
        } else {
            &self.thumb
        };
        let mut lane = lane_cell.borrow_mut();
        if lane.is_none() {
            let name = if request.key.full {
                "bkpr-chat-image-full"
            } else {
                "bkpr-chat-image-thumb"
            };
            match Lane::start(name) {
                Ok(started) => *lane = Some(started),
                Err(_) => return false,
            }
        }
        lane.as_ref().is_some_and(|lane| lane.push(job).is_ok())
    }
}

pub(super) fn fence_chat_images(images: &Images) {
    images.fence_views();
}

impl PaneBrowser {
    pub(super) fn bind_chat_images(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner
            .view
            .global::<ChatImages>()
            .on_resolve(move |post, attachment, full| {
                weak.upgrade().map_or(-1, |owner| {
                    owner.chat_image_resolve(post.as_str(), attachment.as_str(), full)
                })
            });

        let weak = Rc::downgrade(owner);
        owner.view.on_chat_image_visible(
            move |channel, post, attachment, full, occurrence, visit, visible| {
                if let Some(owner) = weak.upgrade() {
                    owner.chat_image_visible(
                        channel.as_str(),
                        Key::new(post.as_str(), attachment.as_str(), full),
                        occurrence,
                        visit,
                        visible,
                    );
                }
            },
        );

        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_open_chat_image(move |channel, post, attachment| {
                if let Some(owner) = weak.upgrade() {
                    owner.open_chat_image(channel.as_str(), post.as_str(), attachment.as_str());
                }
            });

        let weak = Rc::downgrade(owner);
        owner.view.on_close_chat_image(move || {
            if let Some(owner) = weak.upgrade() {
                owner.close_chat_image();
            }
        });

        let weak = Rc::downgrade(owner);
        owner.view.on_chat_image_settled(move || {
            if let Some(owner) = weak.upgrade() {
                owner.finish_chat_image_close();
            }
        });

        owner.clear_chat_image_projection();
    }

    pub(super) fn clear_chat_image_projection(&self) {
        let global = self.view.global::<ChatImages>();
        global.set_states(ModelRc::new(VecModel::from(Vec::<ChatImageState>::new())));
        global.set_visit(0);
        global.set_projection(NEXT_PROJECTION.fetch_add(1, Ordering::Relaxed));
    }

    pub(crate) fn publish_chat_image_projection(&self) {
        let projection = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            remotes
                .selected()
                .map(|catalog| (catalog.chat.images.model(), catalog.chat.images.visit()))
        };
        let global = self.view.global::<ChatImages>();
        if let Some((states, visit)) = projection {
            global.set_states(states);
            global.set_visit(visit);
            global.set_projection(NEXT_PROJECTION.fetch_add(1, Ordering::Relaxed));
        } else {
            self.clear_chat_image_projection();
        }
    }

    pub(super) fn rebuild_chat_image_projection(&self) {
        {
            let remotes = self.remotes.borrow();
            if let Some(catalog) = remotes.selected() {
                catalog.chat.images.reset_projection();
            }
        }
        self.publish_chat_image_projection();
    }

    pub(super) fn publish_chat_image_visit(&self) {
        let visit = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            remotes
                .selected()
                .map(|catalog| catalog.chat.images.visit())
        };
        if let Some(visit) = visit {
            self.view.global::<ChatImages>().set_visit(visit);
        }
    }

    fn chat_image_resolve(&self, post: &str, attachment: &str, full: bool) -> i32 {
        let Ok(remotes) = self.remotes.try_borrow() else {
            return -1;
        };
        remotes.selected().map_or(-1, |catalog| {
            catalog.chat.images.resolve(post, attachment, full)
        })
    }

    fn channel_is_current(&self, channel: &str) -> bool {
        let Ok(remotes) = self.remotes.try_borrow() else {
            return false;
        };
        remotes
            .selected()
            .and_then(|catalog| catalog.chat.selected.as_ref())
            .is_some_and(|selected| selected.id.as_ref() == channel)
    }

    pub(crate) fn reset_chat_viewer_props(&self) {
        self.view.invoke_set_viewer_open(false);
        self.view
            .invoke_set_viewer_content("".into(), "".into(), "".into(), "".into());
    }

    pub(super) fn clear_chat_images(&self) {
        let cleared = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                self.clear_chat_image_projection();
                return;
            };
            let Some(catalog) = remotes.selected() else {
                self.clear_chat_image_projection();
                return;
            };
            catalog.chat.images.clear()
        };
        let _ = cleared;
        self.publish_chat_image_projection();
    }

    pub(super) fn pause_chat_images(&self) {
        {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.pause_loading();
        }
        self.publish_chat_image_visit();
    }

    pub(super) fn retain_chat_images(&self) {
        self.view.set_chat_live(false);
        {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.retain();
        }
        self.view.set_chat_preview(ChatPreview::default());
        self.reset_chat_viewer_props();
        self.runtime.borrow_mut().cancel_chat_attachment();
        self.publish_chat_image_visit();
    }

    pub(super) fn resume_chat_images(self: &Rc<Self>) {
        if !self.view.get_can_connect() || self.page.get() != Page::History {
            return;
        }
        let requests = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.start_wanted()
        };
        self.launch_image_requests(requests);
    }

    fn image_target(
        &self,
        post: &str,
        attachment: &str,
        previewable_only: bool,
    ) -> Option<ImageTarget> {
        let remotes = self.remotes.try_borrow().ok()?;
        let catalog = remotes.selected()?;
        let channel = catalog.chat.selected.clone()?;
        let panes = catalog.panes.clone()?;
        let row = catalog
            .chat
            .history
            .pages
            .iter()
            .flat_map(|page| page.model.iter())
            .find(|row| row.id.as_str() == post)?;
        let file = row
            .attachments
            .iter()
            .find(|file| file.id.as_str() == attachment)?;
        if previewable_only && !file.previewable {
            return None;
        }
        let byte_len = u64::try_from(file.byte_len).ok()?;
        Some(ImageTarget {
            endpoint: catalog.endpoint.clone(),
            panes,
            channel,
            post: post.to_owned(),
            attachment: attachment.to_owned(),
            name: file.name.to_string(),
            description: file.description.to_string(),
            byte_len,
        })
    }

    fn launch_image_requests(self: &Rc<Self>, requests: Vec<StartRequest>) {
        let mut pending: VecDeque<StartRequest> = requests.into();
        while let Some(request) = pending.pop_front() {
            let Some(target) = self.image_target(&request.key.post, &request.key.attachment, true)
            else {
                pending.extend(self.abort_chat_image_request(request));
                continue;
            };
            self.start_chat_image_job(request, target);
        }
    }

    fn abort_chat_image_request(&self, request: StartRequest) -> Vec<StartRequest> {
        let Ok(remotes) = self.remotes.try_borrow() else {
            return Vec::new();
        };
        let Some(catalog) = remotes.selected() else {
            return Vec::new();
        };
        catalog.chat.images.abort_request(&request)
    }

    fn start_chat_image_job(self: &Rc<Self>, request: StartRequest, target: ImageTarget) {
        if request.key.full
            && let Some(status) = source_limit_status(target.byte_len)
        {
            self.complete_chat_image(
                request.key,
                request.attempt,
                Err(LoadError::permanent(status)),
            );
            return;
        }
        let op = if request.key.full {
            full_operation(target)
        } else {
            thumbnail_operation(target)
        };
        let (sender, receiver) = oneshot::channel();
        let weak = Rc::downgrade(self);
        let key = request.key.clone();
        let attempt = request.attempt;
        let spawned = slint::spawn_local(async move {
            let outcome = match receiver.await {
                Ok(outcome) => outcome,
                Err(_) => Err(LoadError::transient("Image loader is unavailable.")),
            };
            if let Some(owner) = weak.upgrade() {
                owner.complete_chat_image(key, attempt, outcome);
            }
        });
        if spawned.is_err() {
            self.complete_chat_image(
                request.key,
                request.attempt,
                Err(LoadError::permanent("Image event loop is unavailable.")),
            );
            return;
        }
        let key = request.key.clone();
        let attempt = request.attempt;
        let submitted = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.submit(request, op, sender)
        };
        if !submitted {
            self.complete_chat_image(
                key,
                attempt,
                Err(LoadError::permanent(
                    "Image loader is busy; close another image and try again.",
                )),
            );
        }
    }

    fn complete_chat_image(self: &Rc<Self>, key: Key, attempt: u64, result: ImageOutcome) {
        let outcome = result.map(|loaded| match loaded {
            Loaded::Empty => None,
            Loaded::Pixels(Pixels { pixels, bytes }) => Some((Image::from_rgba8(pixels), bytes)),
        });
        let (state, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.finish(&key, attempt, outcome)
        };
        if let Some(state) = state
            && key.full
        {
            let current = self.view.get_chat_preview();
            if !current.saving
                && current.post.as_str() == key.post.as_str()
                && current.attachment.as_str() == key.attachment.as_str()
            {
                let mut next = ChatPreview {
                    post: key.post.as_str().into(),
                    attachment: key.attachment.as_str().into(),
                    busy: false,
                    saving: false,
                    status: "".into(),
                    raster: Image::default(),
                };
                if state.available {
                    next.raster = state.image;
                } else if state.failed {
                    next.status = state.status;
                } else {
                    next.status = "No image preview is available.".into();
                }
                self.view.set_chat_preview(next);
            }
        }
        self.launch_image_requests(requests);
    }

    fn chat_image_visible(
        self: &Rc<Self>,
        channel: &str,
        key: Key,
        occurrence: i32,
        visit: i32,
        visible: bool,
    ) {
        if !self.channel_is_current(channel) {
            return;
        }
        if visible
            && !(self.view.get_can_connect()
                && self.view.get_chat_live()
                && self.page.get() == Page::History)
        {
            return;
        }
        if visible
            && self
                .image_target(&key.post, &key.attachment, true)
                .is_none()
        {
            return;
        }
        let requests = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog
                .chat
                .images
                .set_visible(key, occurrence, visible, visit)
        };
        self.launch_image_requests(requests);
    }

    pub(super) fn preview_attachment(self: &Rc<Self>, post: &str, attachment: &str) {
        let current = self.view.get_chat_preview();
        if current.saving && current.busy {
            return;
        }
        if !current.saving && current.post == post && current.attachment == attachment {
            self.clear_attachment_preview();
            let requests = {
                let Ok(remotes) = self.remotes.try_borrow() else {
                    return;
                };
                let Some(catalog) = remotes.selected() else {
                    return;
                };
                catalog.chat.images.start_wanted()
            };
            self.launch_image_requests(requests);
            return;
        }
        let Some(target) = self.image_target(post, attachment, true) else {
            return;
        };
        let key = Key::full(&target.post, &target.attachment);
        let (state, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            let images = &catalog.chat.images;
            let requests = images.set_preview(Some(key.clone()));
            let state = images.state(&key);
            (state, requests)
        };
        let mut next = ChatPreview {
            post: post.into(),
            attachment: attachment.into(),
            busy: false,
            saving: false,
            status: "".into(),
            raster: Image::default(),
        };
        if state.available {
            next.raster = state.image;
        } else if state.failed {
            next.status = state.status;
        } else {
            next.busy = true;
        }
        self.view.set_chat_preview(next);
        self.launch_image_requests(requests);
    }

    pub(super) fn clear_attachment_preview(&self) {
        self.view.set_chat_preview(ChatPreview::default());
        self.runtime.borrow_mut().cancel_chat_attachment();
        let Ok(remotes) = self.remotes.try_borrow() else {
            return;
        };
        if let Some(catalog) = remotes.selected() {
            catalog.chat.images.clear_preview_pin();
        }
    }

    pub(super) fn retire_attachment_preview_pin(self: &Rc<Self>) {
        let requests = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_preview(None)
        };
        self.launch_image_requests(requests);
    }

    fn open_chat_image(self: &Rc<Self>, channel: &str, post: &str, attachment: &str) {
        if !self.channel_is_current(channel)
            || !self.view.get_can_connect()
            || !self.view.get_chat_live()
            || self.page.get() != Page::History
        {
            return;
        }
        let Some(target) = self.image_target(post, attachment, true) else {
            return;
        };
        let key = Key::full(&target.post, &target.attachment);
        self.view.invoke_set_viewer_content(
            target.post.as_str().into(),
            target.attachment.as_str().into(),
            target.title().into(),
            target.fallback().into(),
        );
        let requests = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_viewer(Some(key))
        };
        self.view.invoke_set_viewer_open(true);
        self.launch_image_requests(requests);
    }

    fn close_chat_image(&self) {
        // Keep the viewer identity and image through the Back animation. The
        // settled callback clears them after the outgoing paint has finished.
        self.view.invoke_set_viewer_open(false);
    }

    fn finish_chat_image_close(self: &Rc<Self>) {
        self.view.invoke_set_viewer_open(false);
        self.view
            .invoke_set_viewer_content("".into(), "".into(), "".into(), "".into());
        let requests = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_viewer(None)
        };
        self.launch_image_requests(requests);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32) -> Image {
        let rgba = vec![0u8; width as usize * height as usize * 4];
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, width, height);
        Image::from_rgba8(buffer)
    }

    #[test]
    fn original_bounds_are_checked_before_allocating_and_reject_non_png() {
        assert!(source_limit_status(0).is_some());
        assert!(source_limit_status(MAX_SOURCE_BYTES).is_none());
        assert!(source_limit_status(MAX_SOURCE_BYTES + 1).is_some());
        let error = decode_original_png(b"not a png").err().unwrap();
        assert!(error.permanent);
        assert!(error.status.contains("not a PNG"));
        let mut header = PNG_HEADER.to_vec();
        header.extend_from_slice(&(MAX_DIMENSION + 1).to_be_bytes());
        header.extend_from_slice(&1u32.to_be_bytes());
        let error = decode_original_png(&header).err().unwrap();
        assert!(error.status.contains("preview limit"));
        let mut header = PNG_HEADER.to_vec();
        header.extend_from_slice(&4096u32.to_be_bytes());
        header.extend_from_slice(&4096u32.to_be_bytes());
        let error = decode_original_png(&header).err().unwrap();
        assert!(error.status.contains("decode needs"));
    }

    #[test]
    fn cache_evicts_unpinned_and_keeps_pinned_within_budget() {
        let mut store = Store::default();
        let visit = store.visit;
        let first = Key::full("post-1", "one");
        let requests = store.set_visible(&first, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        let (_, requests) = store.finish(
            &first,
            request.attempt,
            Ok(Some((image(1, 1), MAX_CACHE_BYTES - 16))),
        );
        assert!(requests.is_empty());
        assert!(store.state(&first).available);
        // Unpin the large image; a smaller visible image evicts it instead of
        // exceeding the retained byte budget.
        assert!(store.set_visible(&first, 0, false, visit).is_empty());
        let second = Key::new("post-2", "two", false);
        let requests = store.set_visible(&second, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(&second, request.attempt, Ok(Some((image(1, 1), 32))));
        assert!(store.state(&second).available);
        assert!(!store.state(&first).available);
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
        assert!(store.ready_count <= MAX_CACHE_ENTRIES);

        // A pinned visible image cannot be evicted to make room for another one.
        let mut store = Store::default();
        let visit = store.visit;
        let pinned = Key::full("post-3", "three");
        let requests = store.set_visible(&pinned, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(
            &pinned,
            request.attempt,
            Ok(Some((image(1, 1), MAX_CACHE_BYTES - 8))),
        );
        assert!(store.state(&pinned).available);
        let other = Key::new("post-4", "four", false);
        let requests = store.set_visible(&other, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        let (_, requests) = store.finish(&other, request.attempt, Ok(Some((image(1, 1), 64))));
        assert!(store.state(&other).failed);
        assert!(requests.is_empty());
        assert!(store.state(&pinned).available);
        assert!(store.total_bytes <= MAX_CACHE_BYTES);

        store.set_visible(&pinned, 0, false, visit);
        store.set_visible(&other, 0, false, visit);
        let requests = store.set_visible(&other, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(&other, request.attempt, Ok(Some((image(1, 1), 64))));
        assert!(store.state(&other).available);
        assert!(!store.state(&pinned).available);
    }

    #[test]
    fn finish_is_fenced_by_attempt_and_clear_cancels_loading() {
        let mut store = Store::default();
        let key = Key::full("post", "attachment");
        let requests = store.set_viewer(Some(key.clone()));
        let request = requests.into_iter().next().unwrap();
        store.finish(&key, request.attempt + 1, Ok(Some((image(1, 1), 4))));
        assert!(!store.state(&key).available);
        store.finish(&key, request.attempt, Ok(Some((image(1, 1), 4))));
        assert!(store.state(&key).available);

        let other = Key::full("post", "other");
        let requests = store.set_viewer(Some(other.clone()));
        let request = requests.into_iter().next().unwrap();
        assert!(store.clear());
        assert!(request.cancel.is_cancelled());
        store.finish(&other, request.attempt, Ok(Some((image(1, 1), 4))));
        assert!(!store.state(&other).available);
    }

    #[test]
    fn visibility_counts_occurrences_and_ignores_stale_visits() {
        let mut store = Store::default();
        let visit = store.visit;
        let key = Key::full("post", "shared");
        let first = store.set_visible(&key, 1, true, visit);
        assert_eq!(first.len(), 1);
        let running = first.into_iter().next().unwrap();
        let second = store.set_visible(&key, 2, true, visit);
        assert!(second.is_empty());
        // Hiding one occurrence leaves the other demand alive.
        assert!(store.set_visible(&key, 1, false, visit).is_empty());
        assert!(!running.cancel.is_cancelled());
        assert!(matches!(
            store.slots.get(&key).map(|slot| &slot.state),
            Some(State::Loading { .. })
        ));
        // Hiding the last occurrence cancels and drops the in-flight load.
        assert!(store.set_visible(&key, 2, false, visit).is_empty());
        assert!(running.cancel.is_cancelled());
        assert!(!store.slots.contains_key(&key));

        // A fence clears old visibility and fences callbacks from retired visits.
        let fresh = Key::full("post", "fresh");
        let visit = store.visit;
        let requests = store.set_visible(&fresh, 1, true, visit);
        let old = requests.into_iter().next().unwrap();
        assert!(store.fence_views());
        assert!(old.cancel.is_cancelled());
        let new_visit = store.visit;
        assert_ne!(new_visit, visit);
        assert!(store.set_visible(&fresh, 1, false, visit).is_empty());
        let requests = store.set_visible(&fresh, 1, true, new_visit);
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].explicit);
    }

    #[test]
    fn lane_admission_is_one_per_lane_and_explicit_preempts_background() {
        let mut store = Store::default();
        let visit = store.visit;
        let first = Key::full("post", "one");
        let second = Key::full("post", "two");
        let requests = store.set_visible(&first, 0, true, visit);
        let one = requests.into_iter().next().unwrap();
        assert!(store.set_visible(&second, 0, true, visit).is_empty());
        assert_eq!(store.in_flight[1].as_ref().unwrap().key, first);
        // Finishing the first applies and admits the next wanted background read.
        let (_, requests) = store.finish(&first, one.attempt, Ok(Some((image(1, 1), 4))));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, second);

        // An explicit viewer request preempts a running background read.
        let explicit = Key::full("post", "viewer");
        let requests = store.set_viewer(Some(explicit.clone()));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, explicit);
        assert!(requests[0].explicit);
        assert!(matches!(
            store.slots.get(&second).map(|slot| &slot.state),
            Some(State::Idle)
        ));
    }

    #[test]
    fn negative_and_empty_slots_are_bounded() {
        let mut store = Store::default();
        for index in 0..(MAX_CACHE_ENTRIES + 16) {
            let key = Key::new("post", &format!("empty-{index}"), false);
            let visit = store.visit;
            let requests = store.set_visible(&key, 0, true, visit);
            let request = requests.into_iter().next().unwrap();
            store.finish(&key, request.attempt, Ok(None));
            store.set_visible(&key, 0, false, visit);
        }
        assert!(store.slots.len() <= MAX_CACHE_ENTRIES);
    }

    #[test]
    fn model_updates_only_the_changed_resource_row() {
        let images = Images::default();
        let first = images.resolve("post", "one", true);
        let second = images.resolve("post", "two", true);
        assert_ne!(first, second);
        assert_eq!(first, images.resolve("post", "one", true));
        let key = Key::full("post", "one");
        let visit = images.visit();
        let requests = images.set_visible(key, 0, true, visit);
        assert_eq!(requests.len(), 1);
        let states = images.model();
        assert!(states.row_data(first as usize).unwrap().busy);
        assert!(!states.row_data(second as usize).unwrap().busy);
    }

    #[test]
    fn history_replacement_retires_old_rows_but_reuses_cached_images() {
        let images = Images::default();
        for index in 0..128 {
            images.resolve(&index.to_string(), "old", true);
        }
        let key = Key::full("retained", "image");
        images.resolve(&key.post, &key.attachment, true);
        let request = images
            .set_visible(key.clone(), 0, true, images.visit())
            .remove(0);
        images.finish(&key, request.attempt, Ok(Some((image(2, 1), 8))));
        let _ = images.store.borrow_mut().fence_views();
        images.reset_projection();

        let row = images.resolve(&key.post, &key.attachment, true);
        let states = images.model();
        assert_eq!(states.row_count(), 1);
        assert_eq!(states.row_data(row as usize).unwrap().image.size().width, 2);
    }
}
