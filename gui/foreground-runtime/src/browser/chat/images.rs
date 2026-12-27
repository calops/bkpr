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
use bkpr_mobile_core::chat_images::{
    self, Cancellation, ImageState, Key, LoadError, MAX_CACHE_BYTES, MAX_CACHE_ENTRIES,
    MAX_SOURCE_BYTES, Raster, StartRequest, decode_original, original_size, source_limit_status,
};
use bkpr_mobile_preview::{ChatImageState, ChatImages, ChatPreview};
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
use tokio::sync::oneshot;

const MAX_PENDING_JOBS: usize = 4;
const THUMBNAIL_DEADLINE: Duration = Duration::from_secs(30);
const FULL_DEADLINE: Duration = Duration::from_secs(120);

static NEXT_PROJECTION: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1);
static NEXT_IMAGES: AtomicU64 = AtomicU64::new(1);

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

type ImageFuture = Pin<Box<dyn Future<Output = Result<Loaded, LoadError>>>>;
type ImageOp = Box<dyn FnOnce() -> ImageFuture + Send>;
type ImageOutcome = Result<Loaded, LoadError>;
type ProjectedOutcome = Result<Option<Raster<Image>>, LoadError>;
type Store = chat_images::Store<Image>;

fn image_state(state: ImageState<Image>) -> ChatImageState {
    ChatImageState {
        available: state.available(),
        image: state.image.unwrap_or_default(),
        busy: state.busy,
        failed: state.failed,
        status: state.status.into(),
        aspect: state.aspect,
    }
}

fn raster(pixels: SharedPixelBuffer<Rgba8Pixel>, bytes: usize) -> Raster<Image> {
    Raster {
        aspect: pixels.height() as f32 / pixels.width().max(1) as f32,
        image: Image::from_rgba8(pixels),
        bytes,
    }
}

fn decode_original_png(bytes: &[u8]) -> Result<Loaded, LoadError> {
    let size = original_size(bytes)?;
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(size.0, size.1);
    decode_original(bytes, size, pixels.make_mut_bytes())?;
    Ok(Loaded::Pixels(Pixels {
        pixels,
        bytes: size.2,
    }))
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
pub(in crate::browser) struct Images {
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
            store: RefCell::new(Store::reporting()),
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
        self.store.borrow().totals()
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
        let state = self.state(&key);
        let index = self.model.row_count();
        self.model.push(state);
        self.rows.borrow_mut().insert(key, index);
        i32::try_from(index).unwrap_or(-1)
    }

    pub(super) fn model(&self) -> ModelRc<ChatImageState> {
        ModelRc::new(self.model.clone())
    }

    pub(super) fn visit(&self) -> i32 {
        self.store.borrow().visit()
    }

    fn flush(&self) {
        let updates = self.store.borrow_mut().take_updates();
        if updates.is_empty() {
            return;
        }
        let rows = self.rows.borrow();
        for (key, state) in updates {
            if let Some(&index) = rows.get(&key) {
                self.model.set_row_data(index, image_state(state));
            }
        }
    }

    fn state(&self, key: &Key) -> ChatImageState {
        image_state(self.store.borrow().state(key))
    }

    fn is_live_attempt(&self, key: &Key, attempt: u64) -> bool {
        self.store.borrow().is_live_attempt(key, attempt)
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
            .flat_map(|page| page.rows.0.iter())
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
                .flat_map(|page| page.rows.0.iter())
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
                    Ok(Some(raster(pixels, bytes)))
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
    use bkpr_mobile_core::chat_images::LoadErrorKind;
    use bkpr_protocol::channels::{ChannelId, MessageId};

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
        let message = MessageEntry {
            author: "Agent".into(),
            text: "![image](attachment:img)".into(),
            sequence: 1,
            presentation: MessagePresentation {
                id: Some(MessageId("post".into())),
                ..Default::default()
            },
            attachments: vec![MessageAttachment {
                id: AttachmentId("img".into()),
                name: "image.png".into(),
                description: None,
                mime_type: "image/png".into(),
                byte_len: 1024,
                previewable: true,
            }],
            attachment_spans: Vec::new(),
        };
        let key = Key::full("post", "img");
        let (owner_id, request) = {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes
                .connected
                .iter_mut()
                .find(|catalog| catalog.row.id.as_str() == host.as_str())
                .expect("selected catalog");
            catalog.chat.selected = Some(channel);
            catalog.chat.history.latest(vec![message], None);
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
                Ok(Some(raster(pixel_buffer(1, 1), 40 * 1024 * 1024))),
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

        let cached = Key::new("cached-post", "cached", false);
        let cached_bytes = 40 * 1024 * 1024;
        {
            let remotes = owner.remotes.borrow();
            let images = &remotes.selected().unwrap().chat.images;
            let mut store = images.store.borrow_mut();
            let visit = store.visit();
            let request = store.set_visible(&cached, 0, true, visit).remove(0);
            store.finish(
                &cached,
                request.attempt,
                Ok(Some(raster(pixel_buffer(1, 1), cached_bytes))),
            );
            store.set_visible(&cached, 0, false, visit);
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
        images.finish(
            &key,
            request.attempt,
            Ok(Some(raster(pixel_buffer(2, 1), 8))),
        );
        images.retain_posts(&HashSet::from([key.post.clone()]));
        images.reset_projection();

        let row = images.resolve(&key.post, &key.attachment, true);
        let states = images.model();
        assert_eq!(states.row_count(), 1);
        assert_eq!(states.row_data(row as usize).unwrap().image.size().width, 2);
    }
}
