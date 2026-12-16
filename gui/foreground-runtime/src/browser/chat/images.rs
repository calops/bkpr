//! Authorized chat image loading, bounded cache and viewer/preview projection.
//!
//! Transport authorization stays in the shared foreground transport: thumbnails
//! use [`read_attachment_preview`] and full images use [`download_attachment`].
//! Decode, validation and pixel conversion run on dedicated workers; Slint images
//! are only constructed on the event thread.

use super::super::{Page, PaneBrowser};
use crate::EndpointRequest;
use bkpr_foreground_transport::{
    AttachmentId, ChannelEntry, PaneCatalog, download_attachment, read_attachment_preview,
};
use bkpr_mobile_preview::{ChatImageState, ChatImages, ChatPreview};
use bkpr_protocol::{PixelFormat, image_source::decode_png_rgba};
use slint::{ComponentHandle as _, Image, Model as _, Rgba8Pixel, SharedPixelBuffer};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    future::Future,
    io::{Read, Seek, SeekFrom},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicI32, AtomicU64, Ordering},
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
const MAX_PENDING_JOBS: usize = 24;
const THUMBNAIL_DEADLINE: Duration = Duration::from_secs(30);
const FULL_DEADLINE: Duration = Duration::from_secs(120);
const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);
static NEXT_REVISION: AtomicI32 = AtomicI32::new(1);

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
}

struct QueueState {
    jobs: VecDeque<Job>,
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
        let mut state = self.shared.state.lock().expect("chat image queue");
        if state.closed || state.jobs.len() >= self.shared.capacity {
            return Err(job);
        }
        state.jobs.push_back(job);
        self.shared.ready.notify_one();
        Ok(())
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
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = shared.ready.wait(state).expect("chat image queue wait");
            }
        };
        let Some(job) = job else { break };
        let Job { cancel, op, result } = job;
        if cancel.is_cancelled() {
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
    }
}

#[derive(Clone)]
struct StartRequest {
    key: Key,
    attempt: u64,
    cancel: Cancellation,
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
    visible: bool,
    last_used: u64,
}

#[derive(Default)]
struct Store {
    slots: HashMap<Key, Slot>,
    preview: Option<Key>,
    viewer: Option<Key>,
    tick: u64,
    total_bytes: usize,
    ready_count: usize,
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

    fn pinned(&self, key: &Key) -> bool {
        self.preview.as_ref() == Some(key)
            || self.viewer.as_ref() == Some(key)
            || self.slots.get(key).is_some_and(|slot| slot.visible)
    }

    fn wanted(&self, key: &Key) -> bool {
        self.preview.as_ref() == Some(key)
            || self.viewer.as_ref() == Some(key)
            || self.slots.get(key).is_some_and(|slot| slot.visible)
    }

    fn begin_load(&mut self, key: &Key) -> Option<StartRequest> {
        let slot = self.slots.get_mut(key)?;
        let can_start = matches!(&slot.state, State::Idle)
            || matches!(
                &slot.state,
                State::Failed {
                    permanent: false,
                    ..
                }
            );
        if !can_start {
            return None;
        }
        let attempt = NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let cancel = Cancellation::new();
        slot.state = State::Loading {
            attempt,
            cancel: cancel.clone(),
        };
        Some(StartRequest {
            key: key.clone(),
            attempt,
            cancel,
        })
    }

    fn cancel_if_unwanted(&mut self, key: &Key) -> bool {
        if self.wanted(key) {
            return false;
        }
        let remove = self
            .slots
            .get(key)
            .is_some_and(|slot| matches!(&slot.state, State::Loading { .. } | State::Idle));
        if !remove {
            return false;
        }
        if let Some(slot) = self.slots.remove(key) {
            if let State::Loading { cancel, .. } = slot.state {
                cancel.cancel();
            }
            true
        } else {
            false
        }
    }

    fn set_visible(&mut self, key: &Key, visible: bool) -> (bool, Vec<StartRequest>) {
        if visible {
            if !self.slots.contains_key(key) {
                self.slots.insert(
                    key.clone(),
                    Slot {
                        state: State::Idle,
                        visible: true,
                        last_used: 0,
                    },
                );
            } else if let Some(slot) = self.slots.get_mut(key) {
                slot.visible = true;
            }
            let request = self.begin_load(key);
            let changed = request.is_some();
            (changed, request.into_iter().collect())
        } else {
            let pinned = self.preview.as_ref() == Some(key) || self.viewer.as_ref() == Some(key);
            let mut remove = false;
            if let Some(slot) = self.slots.get_mut(key) {
                slot.visible = false;
                remove = matches!(&slot.state, State::Loading { .. } | State::Idle) && !pinned;
            }
            if remove {
                if let Some(slot) = self.slots.remove(key) {
                    if let State::Loading { cancel, .. } = slot.state {
                        cancel.cancel();
                    }
                    return (true, Vec::new());
                }
            }
            (false, Vec::new())
        }
    }

    fn set_preview(&mut self, key: Option<Key>) -> (bool, Vec<StartRequest>) {
        let mut changed = false;
        let mut requests = Vec::new();
        let old = self.preview.take();
        if old != key {
            if let Some(old_key) = old {
                changed |= self.cancel_if_unwanted(&old_key);
            }
            self.preview = key.clone();
            if let Some(key) = key {
                self.slots.entry(key.clone()).or_insert_with(|| Slot {
                    state: State::Idle,
                    visible: false,
                    last_used: 0,
                });
                if let Some(request) = self.begin_load(&key) {
                    changed = true;
                    requests.push(request);
                }
            }
        } else {
            self.preview = old;
        }
        (changed, requests)
    }

    fn set_viewer(&mut self, key: Option<Key>) -> (bool, Vec<StartRequest>) {
        let mut changed = false;
        let mut requests = Vec::new();
        let old = self.viewer.take();
        if old != key {
            if let Some(old_key) = old {
                changed |= self.cancel_if_unwanted(&old_key);
            }
            self.viewer = key.clone();
            if let Some(key) = key {
                self.slots.entry(key.clone()).or_insert_with(|| Slot {
                    state: State::Idle,
                    visible: false,
                    last_used: 0,
                });
                if let Some(request) = self.begin_load(&key) {
                    changed = true;
                    requests.push(request);
                }
            }
        } else {
            self.viewer = old;
        }
        (changed, requests)
    }

    fn pause_loading(&mut self) -> bool {
        let mut changed = false;
        for slot in self.slots.values_mut() {
            if matches!(&slot.state, State::Loading { .. }) {
                let state = std::mem::replace(&mut slot.state, State::Idle);
                if let State::Loading { cancel, .. } = state {
                    cancel.cancel();
                }
                changed = true;
            }
        }
        changed
    }

    fn start_wanted(&mut self) -> (bool, Vec<StartRequest>) {
        let keys: Vec<_> = self
            .slots
            .keys()
            .filter(|key| self.wanted(key))
            .cloned()
            .collect();
        let mut changed = false;
        let mut requests = Vec::new();
        for key in keys {
            if let Some(request) = self.begin_load(&key) {
                changed = true;
                requests.push(request);
            }
        }
        (changed, requests)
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
        changed
    }

    fn evict(&mut self, keep: &Key) {
        loop {
            if self.total_bytes <= MAX_CACHE_BYTES && self.ready_count <= MAX_CACHE_ENTRIES {
                break;
            }
            let mut victim: Option<(u64, Key)> = None;
            for (key, slot) in self.slots.iter() {
                if key == keep || !matches!(&slot.state, State::Ready { .. }) || self.pinned(key) {
                    continue;
                }
                let candidate = (slot.last_used, key.clone());
                if victim.as_ref().is_none_or(|(tick, _)| candidate.0 < *tick) {
                    victim = Some(candidate);
                }
            }
            let Some((_, victim)) = victim else { break };
            if let Some(slot) = self.slots.remove(&victim) {
                if let State::Ready { bytes, .. } = slot.state {
                    self.total_bytes = self.total_bytes.saturating_sub(bytes);
                    self.ready_count = self.ready_count.saturating_sub(1);
                }
            }
        }
    }

    fn finish(
        &mut self,
        key: &Key,
        attempt: u64,
        outcome: Result<Option<(Image, usize)>, LoadError>,
    ) -> (bool, Option<ChatImageState>) {
        let current = self.slots.get(key).is_some_and(|slot| {
            matches!(&slot.state, State::Loading { attempt: running, .. } if *running == attempt)
        });
        if !current {
            return (false, None);
        }
        match outcome {
            Ok(Some((image, bytes))) => {
                self.tick = self.tick.wrapping_add(1);
                self.total_bytes = self.total_bytes.saturating_add(bytes);
                self.ready_count += 1;
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.last_used = self.tick;
                    slot.state = State::Ready { image, bytes };
                }
                self.evict(key);
                if self.total_bytes > MAX_CACHE_BYTES || self.ready_count > MAX_CACHE_ENTRIES {
                    if let Some(slot) = self.slots.get_mut(key) {
                        if let State::Ready { bytes, .. } =
                            std::mem::replace(&mut slot.state, State::Idle)
                        {
                            self.total_bytes = self.total_bytes.saturating_sub(bytes);
                            self.ready_count = self.ready_count.saturating_sub(1);
                        }
                        slot.state = State::Failed {
                            status: "Image memory is full; close another image and try again."
                                .into(),
                            permanent: false,
                        };
                    }
                }
            }
            Ok(None) => {
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.state = State::Empty;
                }
            }
            Err(error) => {
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.state = State::Failed {
                        status: error.status,
                        permanent: error.permanent,
                    };
                }
            }
        }
        (true, Some(self.state(key)))
    }
}

fn full_operation(target: ImageTarget) -> ImageOp {
    Box::new(move || {
        Box::pin(async move {
            let file = tempfile::tempfile().map_err(|error| {
                LoadError::transient(format!("Could not prepare image file: {error}"))
            })?;
            let downloaded = download_attachment(
                &target.endpoint.config,
                &target.endpoint.pin,
                &target.endpoint.identity,
                &target.panes.session,
                &target.channel,
                AttachmentId(target.attachment.clone()),
                file,
                FULL_DEADLINE,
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
    thumb: RefCell<Option<Lane>>,
    full: RefCell<Option<Lane>>,
}

impl Default for Images {
    fn default() -> Self {
        Self {
            store: RefCell::new(Store::default()),
            thumb: RefCell::new(None),
            full: RefCell::new(None),
        }
    }
}

impl Images {
    pub(super) fn state(&self, post: &str, attachment: &str, full: bool) -> ChatImageState {
        self.store.borrow().state(&Key::new(post, attachment, full))
    }

    pub(super) fn set_visible(&self, key: Key, visible: bool) -> (bool, Vec<StartRequest>) {
        self.store.borrow_mut().set_visible(&key, visible)
    }

    pub(super) fn set_preview(&self, key: Option<Key>) -> (bool, Vec<StartRequest>) {
        self.store.borrow_mut().set_preview(key)
    }

    pub(super) fn set_viewer(&self, key: Option<Key>) -> (bool, Vec<StartRequest>) {
        self.store.borrow_mut().set_viewer(key)
    }

    pub(super) fn pause_loading(&self) -> bool {
        self.store.borrow_mut().pause_loading()
    }

    pub(super) fn start_wanted(&self) -> (bool, Vec<StartRequest>) {
        self.store.borrow_mut().start_wanted()
    }

    pub(super) fn clear(&self) -> bool {
        self.store.borrow_mut().clear()
    }

    pub(super) fn finish(
        &self,
        key: &Key,
        attempt: u64,
        outcome: Result<Option<(Image, usize)>, LoadError>,
    ) -> (bool, Option<ChatImageState>) {
        self.store.borrow_mut().finish(key, attempt, outcome)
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

impl PaneBrowser {
    pub(super) fn bind_chat_images(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner
            .view
            .global::<ChatImages>()
            .on_lookup(move |post, attachment, full| {
                weak.upgrade().map_or_else(empty_image_state, |owner| {
                    owner.chat_image_state(post.as_str(), attachment.as_str(), full)
                })
            });

        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_chat_image_visible(move |channel, post, attachment, full, visible| {
                if let Some(owner) = weak.upgrade() {
                    owner.chat_image_visible(
                        channel.as_str(),
                        post.as_str(),
                        attachment.as_str(),
                        full,
                        visible,
                    );
                }
            });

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
    }

    fn chat_image_state(&self, post: &str, attachment: &str, full: bool) -> ChatImageState {
        let Ok(remotes) = self.remotes.try_borrow() else {
            return empty_image_state();
        };
        remotes
            .selected()
            .map_or_else(empty_image_state, |catalog| {
                catalog.chat.images.state(post, attachment, full)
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

    pub(crate) fn publish_chat_images(&self) {
        let revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
        self.view.global::<ChatImages>().set_revision(revision);
    }

    pub(crate) fn reset_chat_viewer_props(&self) {
        self.view.invoke_set_viewer_open(false);
        self.view
            .invoke_set_viewer_content("".into(), "".into(), "".into(), "".into());
    }

    pub(super) fn clear_chat_images(&self) {
        let changed = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.clear()
        };
        if changed {
            self.publish_chat_images();
        }
    }

    pub(super) fn pause_chat_images(&self) {
        let changed = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.pause_loading()
        };
        if changed {
            self.publish_chat_images();
        }
    }

    pub(super) fn resume_chat_images(self: &Rc<Self>) {
        if !self.view.get_can_connect() || self.page.get() != Page::History {
            return;
        }
        let (changed, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.start_wanted()
        };
        if changed {
            self.publish_chat_images();
        }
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
        for request in requests {
            let Some(target) = self.image_target(&request.key.post, &request.key.attachment, true)
            else {
                self.abort_chat_image_request(request);
                continue;
            };
            self.start_chat_image_job(request, target);
        }
    }

    fn abort_chat_image_request(&self, request: StartRequest) {
        let changed = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            let mut store = catalog.chat.images.store.borrow_mut();
            let matches = store.slots.get(&request.key).is_some_and(|slot| {
                matches!(&slot.state, State::Loading { attempt, .. } if *attempt == request.attempt)
            });
            if matches {
                if let Some(slot) = store.slots.remove(&request.key) {
                    if let State::Loading { cancel, .. } = slot.state {
                        cancel.cancel();
                    }
                }
                true
            } else {
                false
            }
        };
        if changed {
            self.publish_chat_images();
        }
    }

    fn start_chat_image_job(self: &Rc<Self>, request: StartRequest, target: ImageTarget) {
        if let Some(status) = source_limit_status(target.byte_len) {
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
        let _ = submitted;
    }

    fn complete_chat_image(self: &Rc<Self>, key: Key, attempt: u64, result: ImageOutcome) {
        let outcome = result.and_then(|loaded| match loaded {
            Loaded::Empty => Ok(None),
            Loaded::Pixels(pixels) => {
                let Pixels { pixels, bytes } = pixels;
                let image = Image::from_rgba8(pixels);
                Ok(Some((image, bytes)))
            }
        });
        let finished = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.finish(&key, attempt, outcome)
        };
        let (changed, state) = finished;
        if changed {
            self.publish_chat_images();
        }
        let Some(state) = state else { return };
        if !key.full {
            return;
        }
        let current = self.view.get_chat_preview();
        if current.saving
            || current.post.as_str() != key.post.as_str()
            || current.attachment.as_str() != key.attachment.as_str()
        {
            return;
        }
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

    fn chat_image_visible(
        self: &Rc<Self>,
        channel: &str,
        post: &str,
        attachment: &str,
        full: bool,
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
        if visible {
            let Some(_target) = self.image_target(post, attachment, true) else {
                return;
            };
        }
        let key = Key::new(post, attachment, full);
        let (changed, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_visible(key, visible)
        };
        if changed {
            self.publish_chat_images();
        }
        self.launch_image_requests(requests);
    }

    pub(super) fn preview_attachment(self: &Rc<Self>, post: &str, attachment: &str) {
        let current = self.view.get_chat_preview();
        if current.saving && current.busy {
            return;
        }
        if !current.saving && current.post == post && current.attachment == attachment {
            self.clear_attachment_preview();
            return;
        }
        let Some(target) = self.image_target(post, attachment, true) else {
            return;
        };
        let key = Key::full(&target.post, &target.attachment);
        let (changed, requests, state) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            let images = &catalog.chat.images;
            let (changed, requests) = images.set_preview(Some(key.clone()));
            let state = images.state(&key.post, &key.attachment, true);
            (changed, requests, state)
        };
        if changed {
            self.publish_chat_images();
        }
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
        let changed = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_preview(None).0
        };
        if changed {
            self.publish_chat_images();
        }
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
        let (_, requests) = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_viewer(Some(key))
        };
        self.view.invoke_set_viewer_open(true);
        self.publish_chat_images();
        self.launch_image_requests(requests);
    }

    fn close_chat_image(&self) {
        // Keep the viewer identity and image through the Back animation. The
        // settled callback clears them after the outgoing paint has finished.
        self.view.invoke_set_viewer_open(false);
    }

    fn finish_chat_image_close(&self) {
        self.view.invoke_set_viewer_open(false);
        self.view
            .invoke_set_viewer_content("".into(), "".into(), "".into(), "".into());
        let changed = {
            let Ok(remotes) = self.remotes.try_borrow() else {
                return;
            };
            let Some(catalog) = remotes.selected() else {
                return;
            };
            catalog.chat.images.set_viewer(None).0
        };
        if changed {
            self.publish_chat_images();
        }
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
        let first = Key::full("post-1", "one");
        let (changed, requests) = store.set_visible(&first, true);
        assert!(changed);
        let request = requests.into_iter().next().unwrap();
        let (_, state) = store.finish(
            &first,
            request.attempt,
            Ok(Some((image(1, 1), MAX_CACHE_BYTES - 16))),
        );
        assert!(state.unwrap().available);
        // Unpin the large image; a smaller visible image evicts it instead of
        // exceeding the retained byte budget.
        assert!(!store.set_visible(&first, false).0);
        let second = Key::new("post-2", "two", false);
        let (_, requests) = store.set_visible(&second, true);
        let request = requests.into_iter().next().unwrap();
        let (changed, state) = store.finish(&second, request.attempt, Ok(Some((image(1, 1), 32))));
        assert!(changed);
        assert!(state.unwrap().available);
        assert!(store.state(&first).available == false);
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
        assert!(store.ready_count <= MAX_CACHE_ENTRIES);

        // A pinned visible image cannot be evicted to make room for another one.
        let mut store = Store::default();
        let pinned = Key::full("post-3", "three");
        let (_, requests) = store.set_visible(&pinned, true);
        let request = requests.into_iter().next().unwrap();
        let (_, state) = store.finish(
            &pinned,
            request.attempt,
            Ok(Some((image(1, 1), MAX_CACHE_BYTES - 8))),
        );
        assert!(state.unwrap().available);
        let other = Key::new("post-4", "four", false);
        let (_, requests) = store.set_visible(&other, true);
        let request = requests.into_iter().next().unwrap();
        let (_, state) = store.finish(&other, request.attempt, Ok(Some((image(1, 1), 64))));
        let state = state.unwrap();
        assert!(state.failed);
        assert!(store.state(&pinned).available);
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
    }

    #[test]
    fn finish_is_fenced_by_attempt_and_clear_cancels_loading() {
        let mut store = Store::default();
        let key = Key::full("post", "attachment");
        let (changed, requests) = store.set_viewer(Some(key.clone()));
        assert!(changed);
        let request = requests.into_iter().next().unwrap();
        let (changed, _) = store.finish(&key, request.attempt + 1, Ok(Some((image(1, 1), 4))));
        assert!(!changed);
        let (changed, state) = store.finish(&key, request.attempt, Ok(Some((image(1, 1), 4))));
        assert!(changed);
        assert!(state.unwrap().available);

        let other = Key::full("post", "other");
        let (_, requests) = store.set_viewer(Some(other.clone()));
        let request = requests.into_iter().next().unwrap();
        assert!(store.clear());
        assert!(request.cancel.is_cancelled());
        let (changed, _) = store.finish(&other, request.attempt, Ok(Some((image(1, 1), 4))));
        assert!(!changed);
    }
}
