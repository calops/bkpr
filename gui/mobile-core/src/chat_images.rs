//! Demand, budget and eviction of chat images, and the limits of what the app decodes.
//!
//! The front end runs the loads this store asks for and hands back its own decoded images.

use bkpr_protocol::{PixelFormat, image_source::decode_png_rgba_into};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::watch;

/// Largest original the app reads.
pub const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIMENSION: u32 = 4096;
const MAX_DECODED_BYTES: usize = 48 * 1024 * 1024;
/// Memory for loaded images across every chat visit.
pub const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Loaded images across every chat visit.
pub const MAX_CACHE_ENTRIES: usize = 64;
const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);
static NEXT_USE: AtomicU64 = AtomicU64::new(1);

/// Channel- and post-scoped image identity. Keys never cross an immutable post.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    /// Message ID.
    pub post: String,
    /// Attachment ID.
    pub attachment: String,
    /// The original rather than its thumbnail.
    pub full: bool,
}

impl Key {
    /// An image of an attachment.
    pub fn new(post: &str, attachment: &str, full: bool) -> Self {
        Self {
            post: post.to_owned(),
            attachment: attachment.to_owned(),
            full,
        }
    }

    /// The original of an attachment.
    pub fn full(post: &str, attachment: &str) -> Self {
        Self::new(post, attachment, true)
    }

    fn lane(&self) -> usize {
        usize::from(self.full)
    }
}

/// What a failed load means for the next attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadErrorKind {
    /// The image itself cannot be shown.
    Permanent,
    /// Loading again may work.
    Transient,
    /// The host no longer matches its pin or runtime.
    Authority,
}

/// Why an image is not shown.
#[derive(Clone, Debug)]
pub struct LoadError {
    /// Message for the reader.
    pub status: String,
    /// What follows from it.
    pub kind: LoadErrorKind,
}

impl LoadError {
    /// A failure of the image itself.
    pub fn permanent(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            kind: LoadErrorKind::Permanent,
        }
    }

    /// A failure worth retrying.
    pub fn transient(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            kind: LoadErrorKind::Transient,
        }
    }

    /// No room beside the images on screen or open.
    pub fn memory_full() -> Self {
        Self::transient("Image memory is full; close another image and try again.")
    }

    /// Classify a transport failure.
    pub fn from_transport(context: &str, error: anyhow::Error) -> Self {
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

    /// Whether the host authority changed.
    pub fn is_authority(&self) -> bool {
        self.kind == LoadErrorKind::Authority
    }

    /// Whether loading again is pointless.
    pub fn is_permanent(&self) -> bool {
        self.kind == LoadErrorKind::Permanent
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

/// Why an original of this size is not read, or `None` when it is.
pub fn source_limit_status(bytes: u64) -> Option<String> {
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

/// Check an original PNG against the preview limits before allocating its pixels.
///
/// Returns its width, height and decoded RGBA size in bytes.
pub fn original_size(bytes: &[u8]) -> Result<(u32, u32, usize), LoadError> {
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
    Ok((width, height, decoded_len))
}

/// Decode an original of the size [`original_size`] returned into straight-alpha RGBA.
pub fn decode_original(
    bytes: &[u8],
    (width, height, decoded_len): (u32, u32, usize),
    pixels: &mut [u8],
) -> Result<(), LoadError> {
    decode_png_rgba_into(bytes, width, height, PixelFormat::Rgba, decoded_len, pixels)
        .map_err(|error| LoadError::permanent(format!("Could not decode PNG image: {error:#}")))
}

/// Cancels one transfer, such as an image load, an upload or a post.
#[derive(Clone, Debug)]
pub struct Cancellation(Arc<watch::Sender<bool>>);

impl Default for Cancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl Cancellation {
    /// A transfer that was not cancelled.
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self(Arc::new(sender))
    }

    /// Cancel the transfer.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// Whether it was cancelled.
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Wait until it is cancelled; never returns otherwise.
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow() {
                return;
            }
        }
        std::future::pending().await
    }
}

/// A load to start now.
#[derive(Clone, Debug)]
pub struct StartRequest {
    /// Which image.
    pub key: Key,
    /// Identity of this attempt, for [`Store::finish`].
    pub attempt: u64,
    /// Set when the image is no longer wanted.
    pub cancel: Cancellation,
    /// The reader asked for exactly this image.
    pub explicit: bool,
}

enum State<I> {
    Idle,
    Loading { attempt: u64, cancel: Cancellation },
    Ready { image: I, bytes: usize },
    Empty,
    Failed { status: String, permanent: bool },
}

struct Slot<I> {
    state: State<I>,
    visible: HashSet<i32>,
    last_used: u64,
}

struct InFlight {
    key: Key,
    attempt: u64,
}

/// A decoded image.
pub struct Raster<I> {
    /// The front end's image.
    pub image: I,
    /// Memory it takes.
    pub bytes: usize,
    /// Height over width.
    pub aspect: f32,
}

/// What a view shows for one image.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageState<I> {
    /// The image, once loaded.
    pub image: Option<I>,
    /// Loading.
    pub busy: bool,
    /// The last attempt failed.
    pub failed: bool,
    /// Why it failed, or empty.
    pub status: String,
    /// Height over width of the image, even after it was evicted; 0 when never loaded.
    pub aspect: f32,
}

impl<I> ImageState<I> {
    /// Whether the image can be shown.
    pub fn available(&self) -> bool {
        self.image.is_some()
    }
}

/// The images of one chat visit, loaded on demand within a memory budget.
///
/// One original and one thumbnail load at a time. What the reader opened goes first; images on
/// screen or open are never evicted.
pub struct Store<I> {
    slots: HashMap<Key, Slot<I>>,
    aspects: HashMap<Key, f32>,
    preview: Option<Key>,
    viewer: Option<Key>,
    tick: u64,
    total_bytes: usize,
    ready_count: usize,
    visit: i32,
    /// Images changed since the last [`Store::take_updates`], for a front end that asked for them.
    updates: Option<Vec<Key>>,
    in_flight: [Option<InFlight>; 2],
    paused: bool,
}

impl<I> Default for Store<I> {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            aspects: HashMap::new(),
            preview: None,
            viewer: None,
            tick: 0,
            total_bytes: 0,
            ready_count: 0,
            visit: 0,
            updates: None,
            in_flight: [None, None],
            paused: false,
        }
    }
}

impl<I> Drop for Store<I> {
    fn drop(&mut self) {
        for slot in self.slots.values() {
            if let State::Loading { cancel, .. } = &slot.state {
                cancel.cancel();
            }
        }
    }
}

impl<I: Clone> Store<I> {
    /// A store that records changed images until [`Store::take_updates`] takes them. The front
    /// end must take them regularly; one that reads [`Store::state`] uses the default store.
    pub fn reporting() -> Self {
        let mut store = Self::default();
        store.updates = Some(Vec::new());
        store
    }

    /// What to show for an image.
    pub fn state(&self, key: &Key) -> ImageState<I> {
        let mut shown = ImageState {
            image: None,
            busy: false,
            failed: false,
            status: String::new(),
            aspect: self.aspects.get(key).copied().unwrap_or(0.0),
        };
        match self.slots.get(key).map(|slot| &slot.state) {
            Some(State::Ready { image, .. }) => shown.image = Some(image.clone()),
            Some(State::Loading { .. }) => shown.busy = true,
            Some(State::Failed { status, .. }) => {
                shown.failed = true;
                shown.status.clone_from(status);
            }
            Some(State::Idle | State::Empty) | None => {}
        }
        shown
    }

    /// Generation of the current visit; demand from an older one is ignored.
    pub fn visit(&self) -> i32 {
        self.visit
    }

    /// Bytes and number of loaded images.
    pub fn totals(&self) -> (usize, usize) {
        (self.total_bytes, self.ready_count)
    }

    /// The image open in the viewer.
    pub fn viewer(&self) -> Option<&Key> {
        self.viewer.as_ref()
    }

    /// The image previewed inside its attachment card.
    pub fn preview(&self) -> Option<&Key> {
        self.preview.as_ref()
    }

    /// Whether this attempt is still the one being loaded.
    pub fn is_live_attempt(&self, key: &Key, attempt: u64) -> bool {
        self.in_flight[key.lane()]
            .as_ref()
            .is_some_and(|running| running.key == *key && running.attempt == attempt)
            && self.slots.get(key).is_some_and(|slot| {
                matches!(&slot.state, State::Loading { attempt: running, .. } if *running == attempt)
            })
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
        if let Some(updates) = &mut self.updates
            && !updates.contains(key)
        {
            updates.push(key.clone());
        }
    }

    /// Images whose state changed since the last call; none unless the store is
    /// [reporting](Self::reporting).
    pub fn take_updates(&mut self) -> Vec<(Key, ImageState<I>)> {
        let updates = self.updates.as_mut().map(std::mem::take);
        updates
            .into_iter()
            .flatten()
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

    /// Bytes and number of loaded images that may be evicted.
    pub fn unpinned_ready_totals(&self) -> (usize, usize) {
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

    /// When the image evicted next was loaded, comparable between stores.
    pub fn oldest_unpinned_ready_tick(&self) -> Option<u64> {
        self.oldest_unpinned_ready_victim().map(|(tick, _)| tick)
    }

    /// Evict the image off screen that was loaded longest ago. Returns whether there was one.
    pub fn evict_oldest_unpinned_ready(&mut self) -> bool {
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

    /// One occurrence of an image came on or went off screen during `visit`.
    pub fn set_visible(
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

    /// Open or close the attachment preview.
    pub fn set_preview(&mut self, key: Option<Key>) -> Vec<StartRequest> {
        self.change_preview(key, true)
    }

    /// Close the attachment preview without starting other loads.
    pub fn clear_preview_pin(&mut self) {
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

    /// Open or close the viewer.
    pub fn set_viewer(&mut self, key: Option<Key>) -> Vec<StartRequest> {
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

    /// Cancel every load. Returns whether any image changed.
    pub fn pause_loading(&mut self) -> bool {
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

    /// Allow loads again after a pause.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Close open images and stop loading, keeping loaded ones for the next visit.
    pub fn retain(&mut self) -> bool {
        let changed = self.preview.is_some() || self.viewer.is_some();
        self.preview = None;
        self.viewer = None;
        changed | self.pause_loading()
    }

    /// Resume and start what is wanted.
    pub fn start_wanted(&mut self) -> Vec<StartRequest> {
        self.paused = false;
        self.pump()
    }

    /// Give up a request that could not be started.
    pub fn abort_request(&mut self, request: &StartRequest) -> Vec<StartRequest> {
        let matches = self.slots.get(&request.key).is_some_and(|slot| {
            matches!(&slot.state, State::Loading { attempt, .. } if *attempt == request.attempt)
        });
        if matches {
            self.remove_slot(&request.key);
        }
        self.pump()
    }

    /// Drop everything.
    pub fn clear(&mut self) -> bool {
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
        if let Some(updates) = &mut self.updates {
            updates.clear();
        }
        self.visit = self.visit.wrapping_add(1);
        changed
    }

    /// Drop demand for posts that left the history window.
    ///
    /// Returns whether the preview and the viewer were closed.
    pub fn retain_posts(&mut self, present: &HashSet<String>) -> (bool, bool) {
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

    /// Take the outcome of a load; `Ok(None)` means there is no image.
    ///
    /// Returns whether it was still wanted, and the loads to start next.
    pub fn finish(
        &mut self,
        key: &Key,
        attempt: u64,
        outcome: Result<Option<Raster<I>>, LoadError>,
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
        let outcome = match outcome {
            Ok(Some(raster)) if !make_room(|visit| visit(self), raster.bytes) => {
                Err(LoadError::memory_full())
            }
            outcome => outcome,
        };
        match outcome {
            Ok(Some(Raster {
                image,
                bytes,
                aspect,
            })) => {
                if aspect > 0.0 {
                    self.aspects.insert(key.clone(), aspect);
                }
                self.total_bytes = self.total_bytes.saturating_add(bytes);
                self.ready_count += 1;
                let tick = self.next_tick();
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.last_used = tick;
                    slot.state = State::Ready { image, bytes };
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

/// Bytes and number of images that `totals` counts in all stores.
fn combined<I>(
    each_store: &mut impl FnMut(&mut dyn FnMut(&mut Store<I>)),
    totals: fn(&Store<I>) -> (usize, usize),
) -> (usize, usize) {
    let mut sum = (0usize, 0usize);
    each_store(&mut |store| {
        let (bytes, count) = totals(store);
        sum = (sum.0.saturating_add(bytes), sum.1.saturating_add(count));
    });
    sum
}

/// Make room for an image of `incoming` bytes within the budget every chat visit shares.
///
/// `each_store` calls its argument on every store the front end keeps, the one about to take the
/// image included. Evicts the images off screen that were loaded longest ago, whichever store
/// holds them.
///
/// Returns false, evicting nothing, when the image does not fit beside those on screen or open:
/// finish its load with [`LoadError::memory_full`]. Check [`Store::is_live_attempt`] first, so an
/// obsolete load evicts nothing.
pub fn make_room<I: Clone>(
    mut each_store: impl FnMut(&mut dyn FnMut(&mut Store<I>)),
    incoming: usize,
) -> bool {
    let fits = |(bytes, count): (usize, usize)| {
        bytes.saturating_add(incoming) <= MAX_CACHE_BYTES && count < MAX_CACHE_ENTRIES
    };
    let all = combined(&mut each_store, Store::totals);
    if fits(all) {
        return true;
    }
    let unpinned = combined(&mut each_store, Store::unpinned_ready_totals);
    if !fits((
        all.0.saturating_sub(unpinned.0),
        all.1.saturating_sub(unpinned.1),
    )) {
        return false;
    }
    while !fits(combined(&mut each_store, Store::totals)) {
        // Ticks are unique across stores, so the oldest one names a single image.
        let mut oldest: Option<u64> = None;
        each_store(&mut |store| {
            oldest = oldest
                .into_iter()
                .chain(store.oldest_unpinned_ready_tick())
                .min();
        });
        if oldest.is_none() {
            return false;
        }
        each_store(&mut |store| {
            if store.oldest_unpinned_ready_tick() == oldest {
                store.evict_oldest_unpinned_ready();
            }
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raster(width: u32, height: u32, bytes: usize) -> Raster<()> {
        Raster {
            image: (),
            bytes,
            aspect: height as f32 / width as f32,
        }
    }

    #[test]
    fn original_bounds_are_checked_before_allocating_and_reject_non_png() {
        assert!(source_limit_status(0).is_some());
        assert!(source_limit_status(MAX_SOURCE_BYTES).is_none());
        assert!(source_limit_status(MAX_SOURCE_BYTES + 1).is_some());
        let error = original_size(b"not a png").err().unwrap();
        assert!(error.is_permanent());
        assert!(error.status.contains("not a PNG"));
        let mut header = PNG_HEADER.to_vec();
        header.extend_from_slice(&(MAX_DIMENSION + 1).to_be_bytes());
        header.extend_from_slice(&1u32.to_be_bytes());
        let error = original_size(&header).err().unwrap();
        assert!(error.status.contains("preview limit"));
        let mut header = PNG_HEADER.to_vec();
        header.extend_from_slice(&4096u32.to_be_bytes());
        header.extend_from_slice(&4096u32.to_be_bytes());
        let error = original_size(&header).err().unwrap();
        assert!(error.status.contains("decode needs"));
    }

    #[test]
    fn cache_evicts_unpinned_and_keeps_pinned_within_budget() {
        let mut store = Store::<()>::default();
        let visit = store.visit;
        let first = Key::full("post-1", "one");
        let requests = store.set_visible(&first, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        let (_, requests) = store.finish(
            &first,
            request.attempt,
            Ok(Some(raster(1, 1, MAX_CACHE_BYTES - 16))),
        );
        assert!(requests.is_empty());
        assert!(store.state(&first).available());
        // Unpin the large image; a smaller visible image evicts it instead of
        // exceeding the retained byte budget.
        assert!(store.set_visible(&first, 0, false, visit).is_empty());
        let second = Key::new("post-2", "two", false);
        let requests = store.set_visible(&second, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(&second, request.attempt, Ok(Some(raster(1, 1, 32))));
        assert!(store.state(&second).available());
        assert!(!store.state(&first).available());
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
        assert!(store.ready_count <= MAX_CACHE_ENTRIES);

        // A pinned visible image cannot be evicted to make room for another one.
        let mut store = Store::<()>::default();
        let visit = store.visit;
        let pinned = Key::full("post-3", "three");
        let requests = store.set_visible(&pinned, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(
            &pinned,
            request.attempt,
            Ok(Some(raster(1, 1, MAX_CACHE_BYTES - 8))),
        );
        assert!(store.state(&pinned).available());
        let other = Key::new("post-4", "four", false);
        let requests = store.set_visible(&other, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        let (_, requests) = store.finish(&other, request.attempt, Ok(Some(raster(1, 1, 64))));
        assert!(store.state(&other).failed);
        assert!(requests.is_empty());
        assert!(store.state(&pinned).available());
        assert!(store.total_bytes <= MAX_CACHE_BYTES);

        store.set_visible(&pinned, 0, false, visit);
        store.set_visible(&other, 0, false, visit);
        let requests = store.set_visible(&other, 0, true, visit);
        let request = requests.into_iter().next().unwrap();
        store.finish(&other, request.attempt, Ok(Some(raster(1, 1, 64))));
        assert!(store.state(&other).available());
        assert!(!store.state(&pinned).available());
    }

    #[test]
    fn finish_is_fenced_by_attempt_and_clear_cancels_loading() {
        let mut store = Store::<()>::default();
        let key = Key::full("post", "attachment");
        let requests = store.set_viewer(Some(key.clone()));
        let request = requests.into_iter().next().unwrap();
        store.finish(&key, request.attempt + 1, Ok(Some(raster(1, 1, 4))));
        assert!(!store.state(&key).available());
        store.finish(&key, request.attempt, Ok(Some(raster(1, 1, 4))));
        assert!(store.state(&key).available());

        let other = Key::full("post", "other");
        let requests = store.set_viewer(Some(other.clone()));
        let request = requests.into_iter().next().unwrap();
        assert!(store.clear());
        assert!(request.cancel.is_cancelled());
        store.finish(&other, request.attempt, Ok(Some(raster(1, 1, 4))));
        assert!(!store.state(&other).available());
    }

    #[test]
    fn visibility_counts_occurrences_and_ignores_stale_visits() {
        let mut store = Store::<()>::default();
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
        let mut store = Store::<()>::default();
        let visit = store.visit;
        let first = Key::full("post", "one");
        let second = Key::full("post", "two");
        let requests = store.set_visible(&first, 0, true, visit);
        let one = requests.into_iter().next().unwrap();
        assert!(store.set_visible(&second, 0, true, visit).is_empty());
        assert_eq!(store.in_flight[1].as_ref().unwrap().key, first);
        // Finishing the first applies and admits the next wanted background read.
        let (_, requests) = store.finish(&first, one.attempt, Ok(Some(raster(1, 1, 4))));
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
        let mut store = Store::<()>::default();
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
        let mut store = Store::<()>::default();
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
        let mut store = Store::<()>::default();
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
            Ok(Some(raster(4, 2, MAX_CACHE_BYTES - 16))),
        );
        assert_eq!(store.state(&first).aspect, 0.5);
        assert!(store.set_visible(&first, 0, false, visit).is_empty());
        let second = Key::new("post", "thumb", false);
        let request = store
            .set_visible(&second, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&second, request.attempt, Ok(Some(raster(1, 1, 32))));
        assert!(!store.state(&first).available());
        assert!((store.state(&first).aspect - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn rejecting_an_unfit_image_does_not_evict_healthy_cache() {
        let mut store = Store::<()>::default();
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
            Ok(Some(raster(1, 1, MAX_CACHE_BYTES - 16))),
        );
        let healthy = Key::full("post", "healthy");
        let request = store
            .set_visible(&healthy, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&healthy, request.attempt, Ok(Some(raster(1, 1, 16))));
        assert!(store.state(&healthy).available());
        assert!(store.set_visible(&healthy, 0, false, visit).is_empty());
        let unfit = Key::full("post", "unfit");
        let request = store
            .set_visible(&unfit, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&unfit, request.attempt, Ok(Some(raster(1, 1, 64))));
        assert!(store.state(&unfit).failed);
        assert!(store.state(&healthy).available());
        assert!(store.state(&pinned).available());
        assert!(store.total_bytes <= MAX_CACHE_BYTES);
    }

    #[test]
    fn opening_cached_original_does_not_preempt_background_load() {
        let mut store = Store::<()>::default();
        let visit = store.visit;
        let cached = Key::full("post", "cached");
        let request = store
            .set_visible(&cached, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&cached, request.attempt, Ok(Some(raster(1, 1, 4))));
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
        let mut store = Store::<()>::default();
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
    fn history_retention_releases_absent_preview_and_viewer_pins() {
        let mut store = Store::<()>::default();
        let visit = store.visit;
        let present = Key::full("keep", "image");
        let request = store
            .set_visible(&present, 0, true, visit)
            .into_iter()
            .next()
            .unwrap();
        store.finish(&present, request.attempt, Ok(Some(raster(2, 1, 8))));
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
        assert!(store.state(&present).available());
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
    fn negative_and_empty_slots_are_bounded() {
        let mut store = Store::<()>::default();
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

    /// Load an image as a visit shows it, within the budget it shares with `parked`.
    fn show(active: &mut Store<()>, parked: &mut [Store<()>], id: &str, bytes: usize) -> Key {
        let key = Key::full(id, "image");
        let request = active.set_visible(&key, 0, true, active.visit).remove(0);
        let room = make_room(
            |visit| {
                parked.iter_mut().for_each(&mut *visit);
                visit(active);
            },
            bytes,
        );
        let outcome = if room {
            Ok(Some(raster(1, 1, bytes)))
        } else {
            Err(LoadError::memory_full())
        };
        active.finish(&key, request.attempt, outcome);
        key
    }

    #[test]
    fn visits_share_one_byte_budget_and_evict_the_oldest_image_off_screen() {
        const UNIT: usize = MAX_CACHE_BYTES / 8;
        // The oldest image is in the second store, the next one in the first.
        let mut parked = [Store::default(), Store::default()];
        let second = show(&mut parked[1], &mut [], "second", UNIT);
        let first = show(&mut parked[0], &mut [], "first", 2 * UNIT);
        let last = show(&mut parked[1], &mut [], "last", UNIT);
        for store in &mut parked {
            store.retain();
        }

        let mut active = Store::default();
        let shown = show(&mut active, &mut parked, "shown", 5 * UNIT);
        assert!(!parked[1].state(&second).available());
        assert!(parked[0].state(&first).available());
        assert!(parked[1].state(&last).available());

        // The next oldest image makes room, in the other store.
        let added = show(&mut active, &mut parked, "added", 2 * UNIT);
        assert!(!parked[0].state(&first).available());
        assert!(parked[1].state(&last).available());
        assert!(active.state(&shown).available());

        // An image that cannot fit beside the shown ones is refused, and costs no other visit.
        let refused = show(&mut active, &mut parked, "refused", 2 * UNIT);
        assert!(active.state(&refused).failed);
        assert!(parked[1].state(&last).available());
        assert!(active.state(&shown).available());
        assert!(active.state(&added).available());
    }

    #[test]
    fn an_image_open_in_another_visit_counts_against_the_shared_budget() {
        const UNIT: usize = MAX_CACHE_BYTES / 8;
        let mut others = [Store::default()];
        let hidden = show(&mut others[0], &mut [], "hidden", UNIT);
        let visit = others[0].visit;
        others[0].set_visible(&hidden, 0, false, visit);
        let open = show(&mut others[0], &mut [], "open", 5 * UNIT);

        // It would fit in its own store, and still nothing is evicted for it.
        let mut active = Store::default();
        let refused = show(&mut active, &mut others, "refused", 4 * UNIT);
        let state = active.state(&refused);
        assert!(state.failed && !state.available());
        assert!(others[0].state(&open).available());
        assert!(others[0].state(&hidden).available());
    }

    #[test]
    fn visits_share_one_image_count() {
        let mut parked = [Store::default()];
        let kept: Vec<Key> = (0..MAX_CACHE_ENTRIES)
            .map(|index| show(&mut parked[0], &mut [], &index.to_string(), 4))
            .collect();
        parked[0].retain();

        let mut active = Store::default();
        let shown = show(&mut active, &mut parked, "shown", 4);
        assert!(active.state(&shown).available());
        assert!(!parked[0].state(&kept[0]).available());
        assert!(parked[0].state(&kept[1]).available());
        assert_eq!(parked[0].totals().1 + active.totals().1, MAX_CACHE_ENTRIES);
    }

    #[test]
    fn a_store_without_a_consumer_records_no_updates_however_many_images_pass() {
        let mut store = Store::default();
        for index in 0..4 * MAX_CACHE_ENTRIES {
            let post = index.to_string();
            show(&mut store, &mut [], &post, 4);
            store.retain_posts(&HashSet::from([post]));
        }
        assert!(store.take_updates().is_empty());
        assert!(store.slots.len() <= MAX_CACHE_ENTRIES);
        assert!(store.aspects.len() <= MAX_CACHE_ENTRIES);
    }

    #[test]
    fn a_reporting_store_hands_over_each_change_once() {
        let mut other = [Store::reporting()];
        let evicted = show(&mut other[0], &mut [], "evicted", MAX_CACHE_BYTES);
        let updates = other[0].take_updates();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].0 == evicted && updates[0].1.available());
        assert!(other[0].take_updates().is_empty());
        other[0].retain();

        // Making room for another store's image reports what it cost this one.
        show(&mut Store::default(), &mut other, "shown", 4);
        let updates = other[0].take_updates();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].0 == evicted && !updates[0].1.available());

        other[0].clear();
        let again = show(&mut other[0], &mut [], "again", 4);
        assert!(other[0].take_updates().iter().any(|(key, _)| *key == again));
    }
}
