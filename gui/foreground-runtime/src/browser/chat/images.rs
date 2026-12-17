//! Authorized chat image loading, bounded cache and viewer/preview projection.
//!
//! Transport authorization stays in the shared foreground transport: thumbnails
//! use [`read_attachment_preview`] and full images use the bounded original
//! transfer helper. Decode, validation and pixel conversion run on dedicated
//! workers; Slint images are only constructed on the event thread.

use super::super::{Page, PaneBrowser};
use crate::EndpointRequest;
use bkpr_foreground_transport::{
    AttachmentId, ChannelEntry, PaneCatalog, read_attachment, read_attachment_preview,
};
use bkpr_mobile_preview::{ChatImageState, ChatImages, ChatPreview};
use bkpr_protocol::{PixelFormat, image_source::decode_png_rgba_into};
use slint::{
    ComponentHandle as _, Image, Model as _, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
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
static NEXT_IMAGES: AtomicU64 = AtomicU64::new(1);
static NEXT_USE: AtomicU64 = AtomicU64::new(1);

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
    host: String,
    owner: u64,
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

    fn fence(&self) -> RequestFence {
        RequestFence {
            host: self.host.clone(),
            owner: self.owner,
            endpoint: self.endpoint.clone(),
            panes: self.panes.clone(),
            channel_id: self.channel.id.as_ref().to_owned(),
            post: self.post.clone(),
            attachment: self.attachment.clone(),
        }
    }
}

#[derive(Clone)]
struct RequestFence {
    host: String,
    owner: u64,
    endpoint: Arc<EndpointRequest>,
    panes: Arc<PaneCatalog>,
    channel_id: String,
    post: String,
    attachment: String,
}

struct Pixels {
    pixels: SharedPixelBuffer<Rgba8Pixel>,
    bytes: usize,
}

enum Loaded {
    Pixels(Pixels),
    Empty,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadErrorKind {
    Permanent,
    Transient,
    Authority,
}

struct LoadError {
    status: String,
    kind: LoadErrorKind,
}

impl LoadError {
    fn permanent(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            kind: LoadErrorKind::Permanent,
        }
    }

    fn transient(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            kind: LoadErrorKind::Transient,
        }
    }

    fn from_transport(context: &str, error: anyhow::Error) -> Self {
        if error.is::<bkpr_foreground_transport::AuthorityChanged>() {
            Self {
                status: format!("{error:#}"),
                kind: LoadErrorKind::Authority,
            }
        } else {
            Self {
                status: format!("{context}: {error:#}"),
                kind: LoadErrorKind::Transient,
            }
        }
    }

    fn is_authority(&self) -> bool {
        self.kind == LoadErrorKind::Authority
    }

    fn is_permanent(&self) -> bool {
        self.kind == LoadErrorKind::Permanent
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
        aspect: 0.0,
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
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    decode_png_rgba_into(
        bytes,
        width,
        height,
        PixelFormat::Rgba,
        decoded_len,
        pixels.make_mut_bytes(),
    )
    .map_err(|error| LoadError::permanent(format!("Could not decode PNG image: {error:#}")))?;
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
    aspects: HashMap<Key, f32>,
    preview: Option<Key>,
    viewer: Option<Key>,
    tick: u64,
    total_bytes: usize,
    ready_count: usize,
    visit: i32,
    dirty: Vec<Key>,
    in_flight: [Option<InFlight>; 2],
    paused: bool,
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
        let aspect = self.aspects.get(key).copied().unwrap_or(0.0);
        match self.slots.get(key).map(|slot| &slot.state) {
            Some(State::Ready { image, .. }) => ChatImageState {
                image: image.clone(),
                available: true,
                busy: false,
                failed: false,
                status: "".into(),
                aspect,
            },
            Some(State::Loading { .. }) => ChatImageState {
                busy: true,
                aspect,
                ..empty_image_state()
            },
            Some(State::Failed { status, .. }) => ChatImageState {
                failed: true,
                status: status.as_str().into(),
                aspect,
                ..empty_image_state()
            },
            _ => ChatImageState {
                aspect,
                ..empty_image_state()
            },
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
        self.tick = NEXT_USE.fetch_add(1, Ordering::Relaxed);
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

    fn unpinned_ready_totals(&self) -> (usize, usize) {
        let mut bytes = 0usize;
        let mut count = 0usize;
        for (key, slot) in &self.slots {
            if let State::Ready { bytes: size, .. } = &slot.state
                && !self.pinned(key)
            {
                bytes = bytes.saturating_add(*size);
                count += 1;
            }
        }
        (bytes, count)
    }

    fn oldest_unpinned_ready_victim(&self) -> Option<(u64, Key)> {
        let mut victim: Option<(u64, Key)> = None;
        for (key, slot) in &self.slots {
            if !matches!(&slot.state, State::Ready { .. }) || self.pinned(key) {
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
        victim
    }

    fn oldest_unpinned_ready_tick(&self) -> Option<u64> {
        self.oldest_unpinned_ready_victim().map(|(tick, _)| tick)
    }

    fn evict_oldest_unpinned_ready(&mut self) -> bool {
        let Some((_, key)) = self.oldest_unpinned_ready_victim() else {
            return false;
        };
        self.remove_slot(&key)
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
        if self.paused {
            return Vec::new();
        }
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

    fn needs_explicit_start(&self, key: &Key) -> bool {
        self.slots
            .get(key)
            .is_some_and(|slot| matches!(slot.state, State::Idle))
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
            if self.needs_explicit_start(key) {
                self.cancel_current_lane_background(key.lane());
            }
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
            if self.needs_explicit_start(key) {
                self.cancel_current_lane_background(key.lane());
            }
        }
        self.pump()
    }

    #[cfg(test)]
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
        self.paused = true;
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

    fn resume(&mut self) {
        self.paused = false;
    }

    fn retain(&mut self) -> bool {
        let changed = self.preview.is_some() || self.viewer.is_some();
        self.preview = None;
        self.viewer = None;
        changed | self.pause_loading()
    }

    fn start_wanted(&mut self) -> Vec<StartRequest> {
        self.paused = false;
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
            || !self.aspects.is_empty()
            || self.total_bytes != 0
            || self.ready_count != 0;
        for (_, slot) in self.slots.drain() {
            if let State::Loading { cancel, .. } = slot.state {
                cancel.cancel();
            }
        }
        self.aspects.clear();
        self.preview = None;
        self.viewer = None;
        self.paused = false;
        self.total_bytes = 0;
        self.ready_count = 0;
        self.in_flight = [None, None];
        self.dirty.clear();
        self.visit = self.visit.wrapping_add(1);
        changed
    }

    fn retain_posts(&mut self, present: &HashSet<String>) -> (bool, bool) {
        self.visit = self.visit.wrapping_add(1);
        let preview_dropped = self
            .preview
            .as_ref()
            .is_some_and(|key| !present.contains(&key.post));
        let viewer_dropped = self
            .viewer
            .as_ref()
            .is_some_and(|key| !present.contains(&key.post));
        if preview_dropped {
            self.preview = None;
        }
        if viewer_dropped {
            self.viewer = None;
        }
        let keys: Vec<Key> = self.slots.keys().cloned().collect();
        for key in keys {
            if present.contains(&key.post) {
                continue;
            }
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.visible.clear();
            }
            self.cancel_loading_to_idle(&key);
            let remove = self.slots.get(&key).is_some_and(|slot| {
                !matches!(&slot.state, State::Ready { .. }) && !self.roles_explicit(&key)
            });
            if remove {
                self.remove_slot(&key);
            }
        }
        self.aspects.retain(|key, _| {
            present.contains(&key.post)
                || self
                    .slots
                    .get(key)
                    .is_some_and(|slot| matches!(slot.state, State::Ready { .. }))
        });
        (preview_dropped, viewer_dropped)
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
        if !matches {
            return (false, Vec::new());
        }
        match outcome {
            Ok(Some((image, bytes))) => {
                let (unpinned_bytes, unpinned_entries) = self.unpinned_ready_totals();
                let pinned_bytes = self.total_bytes.saturating_sub(unpinned_bytes);
                let pinned_entries = self.ready_count.saturating_sub(unpinned_entries);
                let fits = pinned_bytes.saturating_add(bytes) <= MAX_CACHE_BYTES
                    && pinned_entries.saturating_add(1) <= MAX_CACHE_ENTRIES;
                let tick = self.next_tick();
                if !fits {
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.last_used = tick;
                        slot.state = State::Failed {
                            status: "Image memory is full; close another image and try again."
                                .into(),
                            permanent: false,
                        };
                    }
                } else {
                    let size = image.size();
                    let aspect = if size.width > 0 {
                        size.height as f32 / size.width as f32
                    } else {
                        0.0
                    };
                    if aspect > 0.0 {
                        self.aspects.insert(key.clone(), aspect);
                    }
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                    self.ready_count += 1;
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.last_used = tick;
                        slot.state = State::Ready { image, bytes };
                    }
                    self.evict_ready(key);
                }
                self.mark(key);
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
                let permanent = error.is_permanent();
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.last_used = tick;
                    slot.state = State::Failed {
                        status: error.status,
                        permanent,
                    };
                }
                self.mark(key);
            }
        }
        self.enforce_slot_bound(key);
        (true, self.pump())
    }
}

fn full_operation(target: ImageTarget) -> ImageOp {
    Box::new(move || {
        Box::pin(async move {
            let attachment = read_attachment(
                &target.endpoint.config,
                &target.endpoint.pin,
                &target.endpoint.identity,
                &target.panes.session,
                &target.channel,
                AttachmentId(target.attachment.clone()),
                FULL_DEADLINE,
                MAX_SOURCE_BYTES,
            )
            .await
            .map_err(|error| LoadError::from_transport("Could not load image", error))?;
            if !attachment.mime_type.eq_ignore_ascii_case("image/png") {
                return Err(LoadError::permanent(
                    "Original attachment is not a PNG image.",
                ));
            }
            decode_original_png(&attachment.bytes)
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
            .map_err(|error| LoadError::from_transport("Could not load thumbnail", error))?;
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
    id: u64,
    store: RefCell<Store>,
    model: Rc<VecModel<ChatImageState>>,
    rows: RefCell<HashMap<Key, usize>>,
    thumb: RefCell<Option<Lane>>,
    full: RefCell<Option<Lane>>,
}

impl Default for Images {
    fn default() -> Self {
        Self {
            id: NEXT_IMAGES.fetch_add(1, Ordering::Relaxed),
            store: RefCell::new(Store::default()),
            model: Rc::new(VecModel::from(Vec::new())),
            rows: RefCell::new(HashMap::new()),
            thumb: RefCell::new(None),
            full: RefCell::new(None),
        }
    }
}

impl Images {
    fn owner(&self) -> u64 {
        self.id
    }

    fn drop_lanes(&self) {
        self.thumb.borrow_mut().take();
        self.full.borrow_mut().take();
    }

    fn cache_totals(&self) -> (usize, usize) {
        let store = self.store.borrow();
        (store.total_bytes, store.ready_count)
    }

    fn unpinned_ready_totals(&self) -> (usize, usize) {
        self.store.borrow().unpinned_ready_totals()
    }

    fn oldest_unpinned_ready_tick(&self) -> Option<u64> {
        self.store.borrow().oldest_unpinned_ready_tick()
    }

    fn evict_oldest_unpinned_ready(&self) -> bool {
        let evicted = self.store.borrow_mut().evict_oldest_unpinned_ready();
        self.flush();
        evicted
    }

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

    fn is_live_attempt(&self, key: &Key, attempt: u64) -> bool {
        let store = self.store.borrow();
        store.in_flight[key.lane()]
            .as_ref()
            .is_some_and(|running| running.key == *key && running.attempt == attempt)
            && store.slots.get(key).is_some_and(|slot| {
                matches!(&slot.state, State::Loading { attempt: running, .. } if *running == attempt)
            })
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

    pub(super) fn retain_posts(&self, present: &HashSet<String>) -> (bool, bool) {
        let dropped = self.store.borrow_mut().retain_posts(present);
        self.flush();
        dropped
    }

    fn resume(&self) {
        self.store.borrow_mut().resume();
    }

    pub(super) fn pause_loading(&self) -> bool {
        let changed = self.store.borrow_mut().pause_loading();
        self.drop_lanes();
        self.flush();
        changed
    }

    pub(super) fn retain(&self) -> bool {
        let changed = self.store.borrow_mut().retain();
        self.drop_lanes();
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
        self.drop_lanes();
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
    ) -> Result<(), oneshot::Sender<ImageOutcome>> {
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
                Err(_) => return Err(result),
            }
        }
        let job = Job {
            cancel: request.cancel,
            op,
            result,
            explicit: request.explicit,
        };
        match lane.as_ref().expect("started lane").push(job) {
            Ok(()) => Ok(()),
            Err(job) => Err(job.result),
        }
    }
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

    pub(super) fn reconcile_chat_images(&self, present: &HashSet<String>) -> (bool, bool) {
        let dropped = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return (false, false);
            };
            let Some(catalog) = remotes.selected() else {
                return (false, false);
            };
            catalog.chat.images.retain_posts(present)
        };
        if dropped.0 {
            self.view.set_chat_preview(ChatPreview::default());
        }
        if dropped.1 {
            self.reset_chat_viewer_props();
        }
        dropped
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
            host: catalog.row.id.as_str().to_owned(),
            owner: catalog.chat.images.owner(),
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
        let fence = target.fence();
        if request.key.full
            && let Some(status) = source_limit_status(target.byte_len)
        {
            self.complete_chat_image(
                fence,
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
        let completion_fence = fence.clone();
        let spawned = slint::spawn_local(async move {
            let outcome = match receiver.await {
                Ok(outcome) => outcome,
                Err(_) => Err(LoadError::transient("Image loader is unavailable.")),
            };
            if let Some(owner) = weak.upgrade() {
                owner.complete_chat_image(completion_fence, key, attempt, outcome);
            }
        });
        if spawned.is_err() {
            self.complete_chat_image(
                fence,
                request.key,
                request.attempt,
                Err(LoadError::transient("Image event loop is unavailable.")),
            );
            return;
        }
        let submitted = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.submit(request, op, sender)
        };
        if let Err(sender) = submitted {
            let _ = sender.send(Err(LoadError::transient(
                "Image loader is busy; close another image and try again.",
            )));
        }
    }

    fn image_request_is_current(&self, fence: &RequestFence, key: &Key, attempt: u64) -> bool {
        if self.page.get() != Page::History || !self.view.get_can_connect() {
            return false;
        }
        let Ok(remotes) = self.remotes.try_borrow() else {
            return false;
        };
        let Some(catalog) = remotes.selected() else {
            return false;
        };
        key.post == fence.post
            && key.attachment == fence.attachment
            && catalog.row.id.as_str() == fence.host
            && catalog.chat.images.owner() == fence.owner
            && catalog.chat.images.is_live_attempt(key, attempt)
            && Arc::ptr_eq(&catalog.endpoint, &fence.endpoint)
            && catalog
                .panes
                .as_ref()
                .is_some_and(|panes| panes.session == fence.panes.session)
            && catalog
                .chat
                .selected
                .as_ref()
                .is_some_and(|channel| channel.id.as_ref() == fence.channel_id)
            && catalog
                .chat
                .history
                .pages
                .iter()
                .flat_map(|page| page.model.iter())
                .find(|row| row.id.as_str() == key.post)
                .and_then(|row| {
                    row.attachments
                        .iter()
                        .find(|attachment| attachment.id.as_str() == key.attachment)
                })
                .is_some_and(|attachment| attachment.previewable)
    }

    fn handle_image_authority_failure(
        self: &Rc<Self>,
        fence: &RequestFence,
        key: &Key,
        attempt: u64,
        error: &LoadError,
    ) {
        if !self.image_request_is_current(fence, key, attempt) {
            return;
        }
        let message = slint::format!("Connection authority changed: {}", error.status);
        self.selected_authority_failed(message, "");
    }

    fn image_cache_totals(&self) -> (usize, usize) {
        let remotes = self.remotes.borrow();
        let mut totals = (0usize, 0usize);
        let mut add = |images: &Images| {
            let (bytes, entries) = images.cache_totals();
            totals.0 = totals.0.saturating_add(bytes);
            totals.1 = totals.1.saturating_add(entries);
        };
        for catalog in &remotes.connected {
            add(&catalog.chat.images);
            if let Some(retained) = catalog.retained_chat.as_ref() {
                add(&retained.chat.images);
            }
        }
        totals
    }

    fn image_unpinned_totals(&self) -> (usize, usize) {
        let remotes = self.remotes.borrow();
        let mut totals = (0usize, 0usize);
        let mut add = |images: &Images| {
            let (bytes, entries) = images.unpinned_ready_totals();
            totals.0 = totals.0.saturating_add(bytes);
            totals.1 = totals.1.saturating_add(entries);
        };
        for catalog in &remotes.connected {
            add(&catalog.chat.images);
            if let Some(retained) = catalog.retained_chat.as_ref() {
                add(&retained.chat.images);
            }
        }
        totals
    }

    fn evict_oldest_image_ready(&self) -> bool {
        let mut remotes = self.remotes.borrow_mut();
        let mut oldest: Option<(u64, usize, bool)> = None;
        for (index, catalog) in remotes.connected.iter().enumerate() {
            if let Some(tick) = catalog.chat.images.oldest_unpinned_ready_tick()
                && oldest.is_none_or(|(current, _, _)| tick < current)
            {
                oldest = Some((tick, index, false));
            }
            if let Some(retained) = catalog.retained_chat.as_ref()
                && let Some(tick) = retained.chat.images.oldest_unpinned_ready_tick()
                && oldest.is_none_or(|(current, _, _)| tick < current)
            {
                oldest = Some((tick, index, true));
            }
        }
        let Some((_, index, retained)) = oldest else {
            return false;
        };
        let catalog = &mut remotes.connected[index];
        if retained {
            catalog
                .retained_chat
                .as_mut()
                .is_some_and(|retained| retained.chat.images.evict_oldest_unpinned_ready())
        } else {
            catalog.chat.images.evict_oldest_unpinned_ready()
        }
    }

    fn ensure_image_room(&self, incoming_bytes: usize) -> bool {
        let (total_bytes, total_entries) = self.image_cache_totals();
        let (unpinned_bytes, unpinned_entries) = self.image_unpinned_totals();
        let pinned_bytes = total_bytes.saturating_sub(unpinned_bytes);
        let pinned_entries = total_entries.saturating_sub(unpinned_entries);
        if pinned_bytes.saturating_add(incoming_bytes) > MAX_CACHE_BYTES
            || pinned_entries.saturating_add(1) > MAX_CACHE_ENTRIES
        {
            return false;
        }
        loop {
            let (bytes, entries) = self.image_cache_totals();
            if bytes.saturating_add(incoming_bytes) <= MAX_CACHE_BYTES
                && entries.saturating_add(1) <= MAX_CACHE_ENTRIES
            {
                return true;
            }
            if !self.evict_oldest_image_ready() {
                return false;
            }
        }
    }

    fn complete_chat_image(
        self: &Rc<Self>,
        fence: RequestFence,
        key: Key,
        attempt: u64,
        result: ImageOutcome,
    ) {
        if !self.image_request_is_current(&fence, &key, attempt) {
            return;
        }
        if let Err(error) = &result
            && error.is_authority()
        {
            self.handle_image_authority_failure(&fence, &key, attempt, error);
            return;
        }
        let outcome = match result {
            Ok(Loaded::Empty) => Ok(None),
            Ok(Loaded::Pixels(Pixels { pixels, bytes })) => {
                if self.ensure_image_room(bytes) {
                    Ok(Some((Image::from_rgba8(pixels), bytes)))
                } else {
                    Err(LoadError::transient(
                        "Image memory is full; close another image and try again.",
                    ))
                }
            }
            Err(error) => Err(error),
        };
        let (state, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            if catalog.chat.images.owner() != fence.owner
                || !Arc::ptr_eq(&catalog.endpoint, &fence.endpoint)
            {
                return;
            }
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
            let images = &catalog.chat.images;
            if visible {
                images.resume();
            }
            images.set_visible(key, occurrence, visible, visit)
        };
        self.launch_image_requests(requests);
    }

    pub(super) fn preview_attachment(self: &Rc<Self>, post: &str, attachment: &str, reveal: bool) {
        let current = self.view.get_chat_preview();
        if current.saving && current.busy {
            return;
        }
        if !current.saving && current.post == post && current.attachment == attachment {
            if reveal {
                self.view
                    .invoke_reveal_chat_preview(post.into(), attachment.into());
                return;
            }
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
            images.resume();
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
        if reveal {
            self.view
                .invoke_reveal_chat_preview(post.into(), attachment.into());
        }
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
            catalog.chat.images.resume();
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
    use bkpr_foreground_transport::{MessageAttachment, MessageEntry, MessagePresentation};
    use bkpr_protocol::channels::{
        AttachmentDescriptor, AttachmentMediaType, ChannelId, MessageId,
    };

    fn pixel_buffer(width: u32, height: u32) -> SharedPixelBuffer<Rgba8Pixel> {
        let rgba = vec![0u8; width as usize * height as usize * 4];
        SharedPixelBuffer::clone_from_slice(&rgba, width, height)
    }

    fn image(width: u32, height: u32) -> Image {
        Image::from_rgba8(pixel_buffer(width, height))
    }

    fn live_image_request() -> (Rc<PaneBrowser>, RequestFence, Key, u64) {
        let owner = crate::browser::reconnect::tests::browser();
        let (host, endpoint, panes) = crate::browser::reconnect::tests::workspace_visit(&owner);
        owner.page.set(Page::History);
        let channel = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("desk".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        };
        let attachment = AttachmentDescriptor {
            id: AttachmentId("img".into()),
            media_type: AttachmentMediaType::Png,
            alt_text: None,
            byte_len: 1024,
            file: None,
        };
        let message = MessageEntry {
            author: "Agent".into(),
            text: "![image](attachment:img)".into(),
            sequence: 1,
            presentation: MessagePresentation {
                id: Some(MessageId("post".into())),
                ..Default::default()
            },
            attachments: vec![MessageAttachment {
                reference: attachment.reference(0),
                id: attachment.id,
                name: "image.png".into(),
                description: None,
                mime_type: "image/png".into(),
                byte_len: attachment.byte_len,
                previewable: true,
            }],
            attachment_spans: Vec::new(),
        };
        let row = super::super::Rows::new([message]).expect("one history row");
        let key = Key::full("post", "img");
        let (owner_id, request) = {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes
                .connected
                .iter_mut()
                .find(|catalog| catalog.row.id.as_str() == host.as_str())
                .expect("selected catalog");
            catalog.chat.selected = Some(channel);
            catalog.chat.history.pages.push_back(row);
            let images = &catalog.chat.images;
            let owner_id = images.owner();
            let visit = images.visit();
            let request = images
                .set_visible(key.clone(), 0, true, visit)
                .into_iter()
                .next()
                .expect("initial image request");
            (owner_id, request)
        };
        let fence = RequestFence {
            host: host.as_str().to_owned(),
            owner: owner_id,
            endpoint,
            panes,
            channel_id: "desk".into(),
            post: "post".into(),
            attachment: "img".into(),
        };
        (owner, fence, key, request.attempt)
    }

    #[test]
    fn original_bounds_are_checked_before_allocating_and_reject_non_png() {
        assert!(source_limit_status(0).is_some());
        assert!(source_limit_status(MAX_SOURCE_BYTES).is_none());
        assert!(source_limit_status(MAX_SOURCE_BYTES + 1).is_some());
        let error = decode_original_png(b"not a png").err().unwrap();
        assert!(error.is_permanent());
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
        assert!(store.set_visible(&fresh, 1, true, visit).is_empty());
        let stale = Key::full("post", "stale");
        assert!(store.set_visible(&stale, 1, true, visit).is_empty());
        assert!(!store.slots.contains_key(&stale));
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
    fn thumbnail_and_full_lanes_load_independently() {
        let mut store = Store::default();
        let visit = store.visit;
        let full = Key::full("post", "image");
        let thumb = Key::new("post", "image", false);
        let full_request = store
            .set_visible(&full, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        let thumb_request = store
            .set_visible(&thumb, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(store.in_flight[1].as_ref().unwrap().key, full);
        assert_eq!(store.in_flight[0].as_ref().unwrap().key, thumb);
        assert!(!full_request.cancel.is_cancelled());
        assert!(!thumb_request.cancel.is_cancelled());

        let viewer = Key::full("post", "viewer");
        let requests = store.set_viewer(Some(viewer.clone()));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, viewer);
        assert!(full_request.cancel.is_cancelled());
        assert!(!thumb_request.cancel.is_cancelled());
        assert_eq!(store.in_flight[0].as_ref().unwrap().key, thumb);
    }

    #[test]
    fn pause_blocks_completed_work_until_resumed() {
        let mut store = Store::default();
        let viewer = Key::full("post", "viewer");
        let request = store
            .set_viewer(Some(viewer.clone()))
            .into_iter()
            .next()
            .unwrap();
        assert!(store.pause_loading());
        assert!(request.cancel.is_cancelled());
        assert!(store.paused);
        let (_, requests) = store.finish(
            &viewer,
            request.attempt,
            Err(LoadError::transient("cancelled")),
        );
        assert!(requests.is_empty());
        assert!(store.in_flight.iter().all(Option::is_none));
        let visible = Key::full("post", "visible");
        assert!(store.set_visible(&visible, 0, true, store.visit).is_empty());
        store.resume();
        let requests = store.start_wanted();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, viewer);
    }

    #[test]
    fn evicted_image_keeps_known_aspect_ratio() {
        let mut store = Store::default();
        let visit = store.visit;
        let first = Key::full("post", "wide");
        let request = store
            .set_visible(&first, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(
            &first,
            request.attempt,
            Ok(Some((image(4, 2), MAX_CACHE_BYTES - 16))),
        );
        assert_eq!(store.state(&first).aspect, 0.5);
        assert!(store.set_visible(&first, 0, false, visit).is_empty());
        let second = Key::new("post", "thumb", false);
        let request = store
            .set_visible(&second, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&second, request.attempt, Ok(Some((image(1, 1), 32))));
        assert!(!store.state(&first).available);
        assert!((store.state(&first).aspect - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn rejecting_an_unfit_image_does_not_evict_healthy_cache() {
        let mut store = Store::default();
        let visit = store.visit;
        let pinned = Key::full("post", "pinned");
        let request = store
            .set_visible(&pinned, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(
            &pinned,
            request.attempt,
            Ok(Some((image(1, 1), MAX_CACHE_BYTES - 16))),
        );
        let healthy = Key::full("post", "healthy");
        let request = store
            .set_visible(&healthy, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&healthy, request.attempt, Ok(Some((image(1, 1), 16))));
        assert!(store.state(&healthy).available);
        assert!(store.set_visible(&healthy, 0, false, visit).is_empty());
        let unfit = Key::full("post", "unfit");
        let request = store
            .set_visible(&unfit, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&unfit, request.attempt, Ok(Some((image(1, 1), 64))));
        assert!(store.state(&unfit).failed);
        assert!(store.state(&healthy).available);
        assert!(store.state(&pinned).available);
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
    }

    #[test]
    fn opening_cached_original_does_not_preempt_background_load() {
        let mut store = Store::default();
        let visit = store.visit;
        let cached = Key::full("post", "cached");
        let request = store
            .set_visible(&cached, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&cached, request.attempt, Ok(Some((image(1, 1), 4))));
        assert!(store.set_visible(&cached, 0, false, visit).is_empty());
        let background = Key::full("post", "background");
        let background_request = store
            .set_visible(&background, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        let requests = store.set_preview(Some(cached.clone()));
        assert!(requests.is_empty());
        assert!(!background_request.cancel.is_cancelled());
        assert!(matches!(
            store.slots.get(&background).map(|slot| &slot.state),
            Some(State::Loading { .. })
        ));
        let fresh = Key::full("post", "fresh");
        let requests = store.set_viewer(Some(fresh.clone()));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, fresh);
        assert!(background_request.cancel.is_cancelled());
    }

    #[test]
    fn transient_failures_retry_on_new_demand() {
        let mut store = Store::default();
        let key = Key::full("post", "image");
        let request = store
            .set_viewer(Some(key.clone()))
            .into_iter()
            .next()
            .unwrap();
        store.finish(&key, request.attempt, Err(LoadError::transient("busy")));
        assert!(store.state(&key).failed);
        assert!(store.set_viewer(None).is_empty());
        let requests = store.set_viewer(Some(key.clone()));
        assert_eq!(requests.len(), 1);
        assert!(store.state(&key).busy);
    }

    #[test]
    fn caption_keeps_an_open_preview_but_its_card_button_closes_it() {
        let (owner, _, _, _) = live_image_request();
        owner.view.set_chat_preview(ChatPreview {
            post: "post".into(),
            attachment: "img".into(),
            raster: image(3, 5),
            ..Default::default()
        });
        owner.preview_attachment("post", "img", true);
        let still_open = owner.view.get_chat_preview();
        assert_eq!(still_open.attachment.as_str(), "img");
        assert_eq!(still_open.raster.size().height, 5);
        owner.preview_attachment("post", "img", false);
        assert!(owner.view.get_chat_preview().attachment.is_empty());
    }

    #[test]
    fn history_retention_releases_absent_preview_and_viewer_pins() {
        let mut store = Store::default();
        let visit = store.visit;
        let present = Key::full("keep", "image");
        let request = store
            .set_visible(&present, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&present, request.attempt, Ok(Some((image(2, 1), 8))));
        let preview = Key::full("gone-preview", "image");
        let viewer = Key::full("gone-viewer", "image");
        let _ = store.set_preview(Some(preview.clone()));
        let _ = store.set_viewer(Some(viewer.clone()));
        let present_posts = HashSet::from(["keep".to_owned()]);
        let (preview_dropped, viewer_dropped) = store.retain_posts(&present_posts);
        assert!(preview_dropped);
        assert!(viewer_dropped);
        assert!(store.preview.is_none());
        assert!(store.viewer.is_none());
        assert!(store.state(&present).available);
        assert!(!store.slots.contains_key(&preview));
        assert!(!store.slots.contains_key(&viewer));
    }

    #[test]
    fn transport_authority_errors_are_typed_separately() {
        let authority = LoadError::from_transport(
            "Could not load image",
            anyhow::Error::new(bkpr_foreground_transport::AuthorityChanged("pin mismatch")),
        );
        assert!(authority.is_authority());
        assert!(!authority.is_permanent());
        let transient =
            LoadError::from_transport("Could not load image", anyhow::anyhow!("network"));
        assert!(!transient.is_authority());
        assert!(!transient.is_permanent());
    }

    #[test]
    fn aggregate_cache_budget_evicts_connected_visit_cache() {
        let owner = crate::browser::reconnect::tests::browser();
        let _ = crate::browser::reconnect::tests::workspace_visit(&owner);
        let key = Key::full("retained-post", "large");
        {
            let remotes = owner.remotes.borrow();
            let images = &remotes.connected[0].chat.images;
            let visit = images.visit();
            let request = images
                .set_visible(key.clone(), 0, true, visit)
                .into_iter()
                .next()
                .unwrap();
            images.store.borrow_mut().finish(
                &key,
                request.attempt,
                Ok(Some((image(1, 1), 40 * 1024 * 1024))),
            );
            images.store.borrow_mut().set_visible(&key, 0, false, visit);
            images.retain();
        }
        assert_eq!(owner.image_cache_totals().0, 40 * 1024 * 1024);
        let _ = crate::browser::reconnect::tests::workspace_visit(&owner);
        assert!(owner.ensure_image_room(32 * 1024 * 1024));
        assert_eq!(owner.image_cache_totals().0, 0);
        let remotes = owner.remotes.borrow();
        assert!(!remotes.connected[0].chat.images.state(&key).available);
    }

    #[test]
    fn stale_authority_failure_does_not_retire_a_replaced_session() {
        let (owner, fence, key, attempt) = live_image_request();
        let stale_panes = PaneCatalog {
            session: bkpr_foreground_transport::SessionInfo {
                session_instance_id: "stale-instance".into(),
                ..(*fence.panes).clone().session
            },
            ..(*fence.panes).clone()
        };
        let stale = RequestFence {
            panes: Arc::new(stale_panes),
            ..fence.clone()
        };
        let error = LoadError {
            status: "SSH host key pin mismatch".into(),
            kind: LoadErrorKind::Authority,
        };
        owner.handle_image_authority_failure(&stale, &key, attempt, &error);
        assert!(owner.remotes.borrow().get(&fence.host).is_some());
        owner.handle_image_authority_failure(&fence, &key, attempt, &error);
        assert!(owner.remotes.borrow().get(&fence.host).is_none());
    }

    #[test]
    fn retired_attempt_cannot_retire_remote_or_evict_current_cache() {
        let (owner, fence, key, retired_attempt) = live_image_request();
        let current_attempt = {
            let remotes = owner.remotes.borrow();
            let images = &remotes.selected().unwrap().chat.images;
            assert!(images.store.borrow_mut().pause_loading());
            images.resume();
            let visit = images.visit();
            let requests = images.set_visible(key.clone(), 0, true, visit);
            assert_eq!(requests.len(), 1);
            requests[0].attempt
        };
        assert_ne!(retired_attempt, current_attempt);

        let cached = Key::full("cached-post", "cached");
        let cached_bytes = 40 * 1024 * 1024;
        {
            let remotes = owner.remotes.borrow();
            let images = &remotes.selected().unwrap().chat.images;
            let mut store = images.store.borrow_mut();
            assert!(store.ensure_slot(&cached));
            let slot = store.slots.get_mut(&cached).unwrap();
            slot.state = State::Ready {
                image: image(1, 1),
                bytes: cached_bytes,
            };
            store.total_bytes = store.total_bytes.saturating_add(cached_bytes);
            store.ready_count += 1;
        }

        let authority = LoadError {
            status: "SSH host key pin mismatch".into(),
            kind: LoadErrorKind::Authority,
        };
        owner.complete_chat_image(fence.clone(), key.clone(), retired_attempt, Err(authority));
        assert!(owner.remotes.borrow().get(&fence.host).is_some());

        owner.complete_chat_image(
            fence.clone(),
            key.clone(),
            retired_attempt,
            Ok(Loaded::Pixels(Pixels {
                pixels: pixel_buffer(1, 1),
                bytes: 32 * 1024 * 1024,
            })),
        );
        {
            let remotes = owner.remotes.borrow();
            let images = &remotes.selected().unwrap().chat.images;
            assert!(images.state(&cached).available);
            assert!(images.state(&key).busy);
            assert!(!images.state(&key).available);
        }

        owner.complete_chat_image(
            fence,
            key.clone(),
            current_attempt,
            Ok(Loaded::Pixels(Pixels {
                pixels: pixel_buffer(1, 1),
                bytes: 4,
            })),
        );
        let remotes = owner.remotes.borrow();
        let images = &remotes.selected().unwrap().chat.images;
        assert!(images.state(&key).available);
        assert!(images.state(&cached).available);
    }

    #[test]
    fn pausing_and_retaining_drop_image_worker_lanes() {
        let images = Images::default();
        let key = Key::full("post", "image");
        let visit = images.visit();
        let request = images
            .set_visible(key.clone(), 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        let (sender, _receiver) = oneshot::channel();
        let op: ImageOp = Box::new(|| Box::pin(async { Ok(Loaded::Empty) }));
        assert!(images.submit(request, op, sender).is_ok());
        assert!(images.full.borrow().is_some());
        images.retain();
        assert!(images.full.borrow().is_none());
        assert!(images.thumb.borrow().is_none());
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
        images.retain_posts(&HashSet::from([key.post.clone()]));
        images.reset_projection();

        let row = images.resolve(&key.post, &key.attachment, true);
        let states = images.model();
        assert_eq!(states.row_count(), 1);
        assert_eq!(states.row_data(row as usize).unwrap().image.size().width, 2);
    }
}
