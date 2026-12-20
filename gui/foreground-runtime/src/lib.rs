//! Foreground-only ownership of SSH requests, watches, and Slint projection.

mod appearance;
mod browser;
mod clipboard;
mod input;
mod settings;
pub use appearance::bind_appearance;
pub use bkpr_foreground_transport::ConsentAccess;
pub use browser::{
    AttachmentExportObserver, PaneBrowser, PushChallenge, PushDistributor, PushPlatform, PushTap,
};
pub use clipboard::ClipboardPlatform;
pub use settings::SavedHost;

use anyhow::{Context, Result, anyhow};
pub use bkpr_foreground_transport::DownloadedAttachment;
pub use bkpr_foreground_transport::PushSubscription;
pub use bkpr_foreground_transport::UsageThresholds;
pub use bkpr_foreground_transport::{
    AuthorityChanged, Config, HostPin, HostProfile, PaneCatalog, RemotePreferences, SavedProfile,
    SecureSigner, SessionEntry, SessionRefused, UserIdentity, WatchSession, p256_public_key,
};
use bkpr_foreground_transport::{
    ChannelUpdate, PaneInput, PaneInputReceiver, PaneScene, list_existing_panes,
    list_existing_sessions, watch_existing, watch_existing_with_input,
};
use bkpr_mobile_preview::{ForegroundPane, PaneProjection, Recording};
use input::Input;
use slint::{ComponentHandle, Global, Weak};
use std::{
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

/// An explicit foreground SSH account, endpoint and its trust material.
pub struct EndpointRequest {
    /// Numeric SSH endpoint, account and absolute remote Bkpr executable.
    pub config: Config,
    /// Validated out-of-band Ed25519 host public key.
    pub pin: HostPin,
    /// SSH user identity used only after host verification.
    pub identity: UserIdentity,
}

/// One explicitly selected remote pane.
pub struct PaneRequest {
    /// Connection details for the endpoint that owns this session.
    pub endpoint: Arc<EndpointRequest>,
    /// Exact existing session name; the view cannot create a session.
    pub session: WatchSession,
    /// Exact existing pane ID in this session.
    pub pane: String,
}

/// Owns one Slint terminal global on the event thread and a serialized SSH watch.
///
/// The host must call [`Self::pause`] when the pane is hidden or the app is backgrounded.
/// A paused watch is never resumed automatically. Dropping this owner revokes the watch
/// without joining the worker. Do not have another presenter write the bound global
/// while this owner is attached.
pub struct ForegroundRuntime {
    view: Weak<Recording<'static>>,
    current: Option<Active>,
    worker: Worker,
    input_generation: Rc<Cell<u64>>,
    chat_catalog: Option<FiniteWork>,
    chat_history: Option<FiniteWork>,
    chat_attachment: Option<FiniteWork>,
    chat_upload: Option<WriteWork>,
    chat_post: Option<WriteWork>,
    creation: Option<WriteWork>,
}

impl ForegroundRuntime {
    /// Bind the `Recording` global of a Slint component, such as `ForegroundPane`.
    ///
    /// Call on the Slint event thread. Returns an error if the worker cannot be spawned;
    /// neither binding nor spawning opens a network connection.
    pub fn new<C: ComponentHandle>(component: &C) -> Result<Self>
    where
        for<'a> Recording<'a>: Global<'a, C, StaticSelf = Recording<'static>>,
    {
        let global = component.global::<Recording>();
        Ok(Self {
            view: <Recording<'_> as Global<'_, C>>::as_weak(&global),
            current: None,
            worker: Worker::new()?,
            input_generation: Rc::new(Cell::new(0)),
            chat_catalog: None,
            chat_history: None,
            chat_attachment: None,
            chat_upload: None,
            chat_post: None,
            creation: None,
        })
    }

    /// Explicitly replace any existing watch and start a fresh read-only attachment.
    ///
    /// `request` loads the target on the worker, not the event thread. The previous
    /// generation is revoked before queuing the replacement, which waits for teardown.
    /// The callback runs on the event thread for a current generation only, with success
    /// when the watch ends normally or an error from loading, transport or projection.
    /// Startup scheduling errors are returned directly without invoking the callback.
    pub fn attach(
        &mut self,
        request: impl FnOnce() -> Result<PaneRequest> + Send + 'static,
        on_finished: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.start_pane(request, on_finished, None)
    }

    fn attach_controlled(
        &mut self,
        view: &ForegroundPane,
        request: PaneRequest,
        foreground: bool,
        clipboard: Option<bkpr_foreground_transport::ClipboardReceiver>,
        on_finished: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        let (input, commands) = Input::new(view, self.input_generation.clone(), foreground)?;
        let commands = match clipboard {
            Some(clipboard) => commands.with_clipboard(clipboard),
            None => commands,
        };
        self.start_pane(move || Ok(request), on_finished, Some((input, commands)))
    }

    fn start_pane(
        &mut self,
        request: impl FnOnce() -> Result<PaneRequest> + Send + 'static,
        on_finished: impl FnOnce(Result<()>) + 'static,
        input: Option<(Input, PaneInputReceiver)>,
    ) -> Result<()> {
        self.revoke();
        clear(
            self.view
                .upgrade()
                .context("foreground terminal was dropped")?,
        );

        let (frames, inbox) = mpsc::channel(1);
        let (stop, closed) = watch::channel(false);
        let (finished, result) = oneshot::channel();
        let (input, commands) = match input {
            Some((input, commands)) => (Some(input), Some(commands)),
            None => (None, None),
        };
        let running = input.as_ref().map(Input::running);
        let state = Rc::new(PresentationState {
            valid: Cell::new(true),
            projection: RefCell::new(None),
            result: RefCell::new(result),
            input,
        });
        let ui = slint::spawn_local({
            let view = self.view.clone();
            let state = state.clone();
            async move {
                let projected = present(view.clone(), inbox, running, &state).await;
                state.projection.borrow_mut().take();
                if !state.valid.get() {
                    return;
                }
                let completed = match projected {
                    Ok(()) => poll_fn(|cx| Pin::new(&mut *state.result.borrow_mut()).poll(cx))
                        .await
                        .context("foreground SSH worker ended without an outcome")
                        .flatten(),
                    Err(error) => Err(error),
                };
                if let Some(input) = &state.input {
                    input.retire();
                    if let Some(drained) = input.drained() {
                        let _ = drained.await;
                    }
                }
                if state.valid.replace(false) {
                    if let Some(view) = view.upgrade() {
                        clear(view);
                    }
                    on_finished(completed);
                }
            }
        })?;
        let presentation = Presentation {
            state,
            stop,
            ui: Some(ui),
        };
        let work = Work {
            request: Box::new(request),
            stop: closed,
            frames,
            finished,
            commands,
        };
        self.worker.submit(move || work.run())?;
        self.current = Some(Active::Pane(presentation));
        Ok(())
    }

    fn pane_input(&self) -> Option<&Input> {
        match self.current.as_ref()? {
            Active::Pane(presentation) if presentation.state.valid.get() => {
                presentation.state.input.as_ref()
            }
            _ => None,
        }
    }

    fn refresh_sessions(
        &mut self,
        endpoint: Arc<EndpointRequest>,
        completed: impl FnOnce(Result<Vec<SessionEntry>>) + 'static,
    ) -> Result<()> {
        self.lookup(
            move || async move { read_sessions(&endpoint).await },
            completed,
        )
    }

    /// Inspect one selected session's live pane catalog without attaching a pane view.
    /// A refresh also requires the prior runtime instance. `pause` prevents a late result reaching the UI.
    pub fn panes(
        &mut self,
        endpoint: Arc<EndpointRequest>,
        session: SessionEntry,
        previous: Option<Arc<PaneCatalog>>,
        completed: impl FnOnce(Result<PaneCatalog>) + 'static,
    ) -> Result<()> {
        self.lookup(
            move || async move { read_panes(&endpoint, &session, previous.as_deref()).await },
            completed,
        )
    }

    fn lookup<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        self.pause();
        self.current = Some(Active::Catalog {
            _task: self.worker.lookup(operation, completed)?,
        });
        Ok(())
    }

    fn lookup_chat_catalog<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        FiniteWork::start(&mut self.chat_catalog, operation, completed)
    }

    fn lookup_chat_history<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        FiniteWork::start(&mut self.chat_history, operation, completed)
    }

    fn cancel_chat_lookups(&mut self) {
        FiniteWork::cancel(&mut self.chat_catalog);
        self.cancel_chat_history();
    }

    fn cancel_chat_history(&mut self) {
        FiniteWork::cancel(&mut self.chat_history);
    }

    fn lookup_chat_attachment<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        FiniteWork::start(&mut self.chat_attachment, operation, completed)
    }

    fn cancel_chat_attachment(&mut self) {
        FiniteWork::cancel(&mut self.chat_attachment);
    }

    fn start_chat_upload<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        WriteWork::start(&mut self.chat_upload, operation, completed)
    }

    fn stop_chat_upload(&mut self) {
        WriteWork::stop(&mut self.chat_upload);
    }

    fn chat_upload_busy(&self) -> bool {
        self.chat_upload
            .as_ref()
            .is_some_and(|work| work.running.get())
    }

    fn start_chat_post<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        WriteWork::start(&mut self.chat_post, operation, completed)
    }

    fn cancel_chat_post(&mut self) {
        WriteWork::stop(&mut self.chat_post);
    }

    fn start_creation<T: Send + 'static, F: Future<Output = Result<T>>>(
        &mut self,
        operation: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        WriteWork::start(&mut self.creation, operation, completed)
    }

    fn cancel_creation(&mut self) {
        WriteWork::stop(&mut self.creation);
    }

    fn watch_chat<F: Future<Output = Result<()>>>(
        &mut self,
        operation: impl FnOnce(watch::Receiver<bool>, mpsc::Sender<ChannelUpdate>) -> F + Send + 'static,
        mut updated: impl FnMut(ChannelUpdate) + 'static,
        completed: impl FnOnce(Result<()>) + 'static,
    ) -> Result<()> {
        self.cancel_chat_attachment();
        if self.revoke_current() {
            self.clear_projection();
        }
        let (stop, closed) = watch::channel(false);
        let (updates, mut inbox) = mpsc::channel(1);
        let (finished, result) = oneshot::channel();
        let ui = slint::spawn_local(async move {
            while let Some(update) = inbox.recv().await {
                updated(update);
            }
            completed(
                result
                    .await
                    .context("foreground chat worker stopped")
                    .flatten(),
            );
        })?;
        let active = Active::Chat {
            _task: ChatTask { stop, ui: Some(ui) },
        };
        self.worker.submit(move || {
            let outcome = if *closed.borrow() {
                Ok(())
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|rt| rt.block_on(operation(closed, updates)))
            };
            let _ = finished.send(outcome);
        })?;
        self.current = Some(active);
        Ok(())
    }

    /// Immediately revoke queued projection and clear the terminal, signaling cancellation.
    ///
    /// This does not wait for the worker. No further poll or retry is requested; the worker
    /// may still be performing the transport's bounded detach.
    pub fn pause(&mut self) {
        if self.revoke() {
            self.clear_projection();
        }
    }

    fn clear_projection(&self) {
        if let Some(view) = self.view.upgrade() {
            clear(view);
        }
    }

    /// Cancel and join the worker after the event loop has exited.
    ///
    /// This can block for transport teardown. Report any final transport error that was
    /// not already handed to the completion callback. Event handlers should use `pause`.
    pub fn shutdown(mut self) -> Result<()> {
        let outcome = match self.current.as_ref() {
            Some(Active::Pane(pane)) => Some(pane.state.clone()),
            _ => None,
        };
        self.pause();
        self.stop_chat_upload();
        self.cancel_chat_post();
        self.cancel_creation();
        let catalog = self.chat_catalog.map(|lookup| lookup.worker.join());
        let history = self.chat_history.map(|lookup| lookup.worker.join());
        let attachment = self.chat_attachment.map(|lookup| lookup.worker.join());
        let upload = self.chat_upload.map(|upload| upload.worker.join());
        let post = self.chat_post.map(|post| post.worker.join());
        let creation = self.creation.map(|creation| creation.worker.join());
        self.worker.join()?;
        catalog.transpose()?;
        history.transpose()?;
        attachment.transpose()?;
        upload.transpose()?;
        post.transpose()?;
        creation.transpose()?;
        outcome
            .and_then(|state| state.result.borrow_mut().try_recv().ok())
            .unwrap_or(Ok(()))
    }

    fn revoke(&mut self) -> bool {
        self.cancel_chat_lookups();
        self.cancel_chat_attachment();
        self.revoke_current()
    }

    fn revoke_current(&mut self) -> bool {
        let Some(current) = self.current.take() else {
            return false;
        };
        drop(current);
        self.worker.clear_pending();
        true
    }
}

async fn read_sessions(endpoint: &EndpointRequest) -> Result<Vec<SessionEntry>> {
    list_existing_sessions(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        Duration::from_secs(30),
    )
    .await
}

async fn read_panes(
    endpoint: &EndpointRequest,
    session: &SessionEntry,
    previous: Option<&PaneCatalog>,
) -> Result<PaneCatalog> {
    list_existing_panes(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        session,
        previous.map(|catalog| catalog.session.session_instance_id.as_str()),
        Duration::from_secs(30),
    )
    .await
}

enum Active {
    Pane(Presentation),
    Catalog { _task: CatalogTask },
    Chat { _task: ChatTask },
}

struct FiniteWork {
    task: Option<CatalogTask>,
    worker: Worker,
}

impl FiniteWork {
    fn start<T: Send + 'static, F: Future<Output = Result<T>>>(
        slot: &mut Option<Self>,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        Self::cancel(slot);
        if slot.is_none() {
            *slot = Some(Self {
                task: None,
                worker: Worker::new()?,
            });
        }
        let work = slot.as_mut().expect("finite foreground worker");
        work.task = Some(work.worker.lookup(operation, completed)?);
        Ok(())
    }

    fn cancel(slot: &mut Option<Self>) {
        if let Some(work) = slot {
            work.task.take();
            work.worker.clear_pending();
        }
    }
}

struct WriteWork {
    task: Option<CatalogTask>,
    worker: Worker,
    running: Rc<Cell<bool>>,
}

impl WriteWork {
    fn start<T: Send + 'static, F: Future<Output = Result<T>>>(
        slot: &mut Option<Self>,
        operation: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<()> {
        if slot.is_none() {
            *slot = Some(Self {
                task: None,
                worker: Worker::new()?,
                running: Rc::new(Cell::new(false)),
            });
        }
        let work = slot.as_mut().expect("finite foreground write worker");
        anyhow::ensure!(
            !work.running.get(),
            "previous write is still being resolved"
        );
        let running = work.running.clone();
        work.task = Some(work.worker.finite(operation, move |result| {
            running.set(false);
            completed(result);
        })?);
        work.running.set(true);
        Ok(())
    }

    fn stop(slot: &mut Option<Self>) {
        // The operation owns the cancellation race and returns its already
        // verified receipt even if the socket is closed before detach completes.
        if let Some(task) = slot.as_mut().and_then(|work| work.task.as_mut()) {
            task.stop.take();
        }
    }
}

struct CatalogTask {
    stop: Option<oneshot::Sender<()>>,
    ui: Option<slint::JoinHandle<()>>,
}

impl Drop for CatalogTask {
    fn drop(&mut self) {
        if let Some(ui) = self.ui.take() {
            ui.abort();
        }
    }
}

struct ChatTask {
    stop: watch::Sender<bool>,
    ui: Option<slint::JoinHandle<()>>,
}

impl Drop for ChatTask {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(ui) = self.ui.take() {
            ui.abort();
        }
    }
}

struct PresentationState {
    valid: Cell<bool>,
    projection: RefCell<Option<PaneProjection>>,
    result: RefCell<oneshot::Receiver<Result<()>>>,
    input: Option<Input>,
}

struct Presentation {
    state: Rc<PresentationState>,
    stop: watch::Sender<bool>,
    ui: Option<slint::JoinHandle<()>>,
}

impl Drop for Presentation {
    fn drop(&mut self) {
        self.state.valid.set(false);
        if let Some(input) = &self.state.input {
            input.retire();
        }
        self.stop.send_replace(true);
        if let Some(ui) = self.ui.take() {
            ui.abort();
        }
        if let Ok(mut projection) = self.state.projection.try_borrow_mut() {
            projection.take();
        }
    }
}

async fn present(
    view: Weak<Recording<'static>>,
    mut inbox: mpsc::Receiver<PaneScene>,
    mut running: Option<watch::Receiver<bool>>,
    state: &PresentationState,
) -> Result<()> {
    loop {
        let frame = tokio::select! {
            biased;
            ready = async {
                let running = running.as_mut()?;
                running.changed().await.ok()?;
                let ready = *running.borrow_and_update();
                Some(ready)
            }, if running.is_some() => {
                if let Some(input) = &state.input {
                    input.set_running(ready.unwrap_or(false));
                }
                if ready.is_none() {
                    running = None;
                }
                continue;
            }
            frame = inbox.recv() => frame,
        };
        let Some(frame) = frame else { break };
        let Some(view) = view.upgrade() else {
            state.valid.set(false);
            break;
        };
        if !publish_if_current(&state.valid, frame.scene, frame.projected, |scene| {
            state
                .projection
                .borrow_mut()
                .get_or_insert_with(PaneProjection::default)
                .project(view, scene)
                .map_err(|message| anyhow!("projecting scene {}: {message}", frame.revision))
        })? {
            break;
        }
    }
    Ok(())
}

fn publish_if_current<T>(
    valid: &Cell<bool>,
    update: T,
    projected: oneshot::Sender<()>,
    publish: impl FnOnce(T) -> Result<()>,
) -> Result<bool> {
    if !valid.get() || projected.is_closed() {
        return Ok(false);
    }
    publish(update)?;
    Ok(valid.get() && projected.send(()).is_ok())
}

fn clear(view: Recording<'_>) {
    view.set_columns(0);
    view.set_rows(0);
    view.set_cell_width(0);
    view.set_cell_height(0);
    view.set_caret_visible(false);
    view.set_caret_col(0);
    view.set_caret_row(0);
    view.set_caret_shape(Default::default());
    view.set_caret(Default::default());
    view.set_explicit_caret(false);
    view.set_grid(Default::default());
    view.set_behind(Default::default());
    view.set_inline_images(Default::default());
    view.set_overlays(Default::default());
    view.set_behind_textures(Default::default());
    view.set_inline_textures(Default::default());
    view.set_overlay_textures(Default::default());
}

struct Work {
    request: Box<dyn FnOnce() -> Result<PaneRequest> + Send>,
    stop: watch::Receiver<bool>,
    frames: mpsc::Sender<PaneScene>,
    finished: oneshot::Sender<Result<()>>,
    commands: Option<PaneInputReceiver>,
}

impl Work {
    fn run(self) {
        let Self {
            request,
            stop,
            frames,
            finished,
            commands,
        } = self;
        let outcome = (|| {
            if *stop.borrow() {
                return Ok(());
            }
            let request = request()?;
            if *stop.borrow() {
                return Ok(());
            }
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let endpoint = &request.endpoint;
                    if let Some(commands) = commands {
                        let WatchSession::Exact(session) = request.session else {
                            return Err(anyhow!("input requires a discovered session instance"));
                        };
                        watch_existing_with_input(
                            &endpoint.config,
                            &endpoint.pin,
                            &endpoint.identity,
                            session,
                            request.pane,
                            stop,
                            frames,
                            commands,
                        )
                        .await
                    } else {
                        watch_existing(
                            &endpoint.config,
                            &endpoint.pin,
                            &endpoint.identity,
                            request.session,
                            request.pane,
                            stop,
                            frames,
                        )
                        .await
                    }
                })
        })();
        let _ = finished.send(outcome);
    }
}

type Job = Box<dyn FnOnce() + Send>;

struct Worker {
    pending: Arc<Mutex<Option<Job>>>,
    ready: SyncSender<()>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn new() -> Result<Self> {
        // A single replaceable slot keeps rapid switches bounded during detach.
        let pending = Arc::new(Mutex::new(None::<Job>));
        let (ready, queued) = sync_channel(1);
        let thread = thread::Builder::new()
            .name("foreground-ssh".into())
            .spawn({
                let pending = pending.clone();
                move || {
                    while queued.recv().is_ok() {
                        let work = pending.lock().expect("foreground work slot").take();
                        if let Some(work) = work {
                            work();
                        }
                    }
                }
            })?;
        Ok(Self {
            pending,
            ready,
            thread,
        })
    }

    fn lookup<T: Send + 'static, F: Future<Output = Result<T>>>(
        &self,
        operation: impl FnOnce() -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<CatalogTask> {
        self.finite(
            move |closed| async move {
                tokio::select! {
                    biased;
                    _ = closed => Err(anyhow!("foreground catalog cancelled")),
                    result = operation() => result,
                }
            },
            completed,
        )
    }

    fn finite<T: Send + 'static, F: Future<Output = Result<T>>>(
        &self,
        operation: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
        completed: impl FnOnce(Result<T>) + 'static,
    ) -> Result<CatalogTask> {
        let (stop, closed) = oneshot::channel::<()>();
        let (finished, result) = oneshot::channel::<Result<T>>();
        let ui = slint::spawn_local(async move {
            completed(
                result
                    .await
                    .context("foreground catalog worker stopped")
                    .flatten(),
            );
        })?;
        let task = CatalogTask {
            stop: Some(stop),
            ui: Some(ui),
        };
        self.submit(move || {
            let outcome = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|rt| rt.block_on(async move { operation(closed).await }));
            let _ = finished.send(outcome);
        })?;
        Ok(task)
    }

    fn submit(&self, work: impl FnOnce() + Send + 'static) -> Result<()> {
        self.pending
            .lock()
            .expect("foreground work slot")
            .replace(Box::new(work));
        match self.ready.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => {
                self.clear_pending();
                Err(anyhow!("foreground SSH worker has stopped"))
            }
        }
    }

    fn clear_pending(&self) {
        let pending = self.pending.lock().expect("foreground work slot").take();
        drop(pending);
    }

    fn join(self) -> Result<()> {
        drop(self.ready);
        self.thread
            .join()
            .map_err(|_| anyhow!("foreground SSH worker panicked"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revocation_blocks_queued_projection_and_its_receipt() {
        let (_finished, result) = oneshot::channel();
        let state = Rc::new(PresentationState {
            valid: Cell::new(true),
            projection: RefCell::new(None),
            result: RefCell::new(result),
            input: None,
        });
        let (stop, stopped) = watch::channel(false);
        let current = Presentation {
            state: state.clone(),
            stop,
            ui: None,
        };
        let (projected, mut receipt) = oneshot::channel();
        drop(current);
        assert!(*stopped.borrow());
        assert!(
            !publish_if_current(&state.valid, (), projected, |()| panic!(
                "retired scene painted"
            ))
            .unwrap()
        );
        assert_eq!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    #[test]
    fn only_a_successful_current_projection_acknowledges_the_frame() {
        let valid = Cell::new(true);
        let (projected, mut receipt) = oneshot::channel();
        assert!(
            publish_if_current(&valid, (), projected, |()| {
                assert_eq!(receipt.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(receipt.try_recv(), Ok(()));

        let (projected, mut receipt) = oneshot::channel();
        assert!(
            publish_if_current(&valid, (), projected, |()| Err(anyhow!("invalid scene"))).is_err()
        );
        assert_eq!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );

        let (projected, mut receipt) = oneshot::channel();
        assert!(
            !publish_if_current(&valid, (), projected, |()| {
                valid.set(false);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    #[test]
    fn only_the_latest_queued_target_loads_after_running_work_ends() {
        fn job(
            request: impl FnOnce() -> Result<PaneRequest> + Send + 'static,
            stop: watch::Receiver<bool>,
        ) -> (Work, oneshot::Receiver<Result<()>>) {
            let (finished, result) = oneshot::channel();
            let (frames, _) = mpsc::channel(1);
            (
                Work {
                    request: Box::new(request),
                    stop,
                    frames,
                    finished,
                    commands: None,
                },
                result,
            )
        }

        let worker = Worker::new().unwrap();
        let (_stop, closed) = watch::channel(false);
        let (entered, loading) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let (running, _) = job(
            move || {
                entered.send(()).unwrap();
                resume.recv().unwrap();
                Err(anyhow!("original target failed"))
            },
            closed.clone(),
        );
        worker.submit(move || running.run()).unwrap();
        loading
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        let (superseded, mut replaced) = job(|| panic!("superseded target loaded"), closed.clone());
        worker.submit(move || superseded.run()).unwrap();
        let (latest, mut result) = job(|| Err(anyhow!("latest target failed")), closed);
        worker.submit(move || latest.run()).unwrap();
        assert!(matches!(
            replaced.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(
            result.try_recv().unwrap().unwrap_err().to_string(),
            "latest target failed"
        );
    }
}
