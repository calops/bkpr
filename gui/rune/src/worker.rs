//! Executes [`Command`]s with the existing foreground SSH transport on one dedicated thread.
//!
//! The worker owns one endpoint per connected remote and every watch. Only discovery retries
//! (1/2/4/8/16 s backoff); mutations, posts and input are never
//! retried or replayed, and ambiguity is reported as such. Blocking work (keystore, host store,
//! file copies) runs on Tokio's blocking pool, and the first two one after another, without
//! holding up other commands. The model revokes approvals and cancels connections itself, so
//! losing the foreground doesn't wait for a queued command. Dropping the [`Worker`] closes its
//! queue; the thread then stops every watch and exits without the UI thread joining it.

use crate::appearance::GlassBlur;
use crate::consent::ClipboardAnswer;
use crate::hosts::{self, Change, HostEntry};
use crate::identity::{Identities, KeyError};
use crate::model::{
    ChannelRef, Command, Discovery, Event, Fault, FaultKind, HostKey, UploadSource,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_foreground_transport::{
    AttachmentDescriptor, AttachmentId, AuthorityChanged, ChannelUpdate, ChannelWatchUpdates,
    ClipboardDecision, ClipboardPending, ClipboardResponse, ClipboardSender, ConsentAccess,
    CreationOutcome, DownloadedAttachment, Endpoint, HostProfile, MAX_ATTACHMENT_BYTES,
    PaneInputOutcome, PaneInputSender, PaneScene, PostOutcome, QuestionOutcome, RoleApproval,
    RoleDecision, SessionListFailed, SessionRefused, Size, SshPasswordAvailable, UsageView,
    UserIdentity, clipboard_channel, create_agent, create_shell, discover_host_key,
    download_attachment_with_progress, enroll_ssh_key, find_workspace_channel, list_existing_panes,
    list_existing_sessions, list_managed_harnesses, list_workspace_channels, new_post_key,
    pane_input_channel, post_channel, read_attachment, read_attachment_preview,
    read_channel_history, read_channel_roster, read_question_form, resolve_question,
    upload_channel_file, watch_channel, watch_existing_with_input, watch_role_approvals,
    watch_usage,
};
use bkpr_mobile_core::chat_draft::PostRequest;
use bkpr_mobile_core::chat_images::{
    Cancellation, Key, LoadError, MAX_SOURCE_BYTES, Raster, decode_original, original_size,
};
use bkpr_mobile_core::chat_widgets::ScriptRequest;
use bkpr_mobile_core::platform::{
    AttachmentExport, CLIPBOARD_TIMED_OUT, ClipboardPlatform, ExportTransfer, clipboard_outcome,
    clipboard_unconfirmed,
};
use bkpr_mobile_core::push::{Job, PAIRING_POLL, PushPlatform, PushTap, TAP_UNAVAILABLE};
use bkpr_widget_client::{Launcher, Programs, Support};
use rune::{FileHandle, Pixels};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

/// Bound for each discovery, history, post or creation exchange.
const DEADLINE: Duration = Duration::from_secs(30);

const CREATION_SIZE: Size = Size {
    cols: 80,
    rows: 24,
    cell_width: 8,
    cell_height: 16,
};
/// Outer bound for key installation, above the transport's own timeouts.
const ENROLL_DEADLINE: Duration = Duration::from_secs(60);
/// Bound for uploads and saves.
const TRANSFER_DEADLINE: Duration = Duration::from_secs(600);
/// Bound for an original image read.
const ORIGINAL_DEADLINE: Duration = Duration::from_secs(120);
/// Bound for one answered clipboard request.
const CLIPBOARD_DEADLINE: Duration = Duration::from_secs(10);
/// Seconds between discovery attempts.
const BACKOFF: [u64; 5] = [1, 2, 4, 8, 16];

/// How the host platform serves push notifications.
pub enum PushService {
    /// It has no push connector.
    None,
    /// Its connector could not be started, for this reason.
    Unavailable(&'static str),
    /// The connector.
    Ready(Arc<dyn PushPlatform>),
}

/// The page's colour over a system bar, which fades out just past it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BarPaper {
    /// Height of the bar in screen pixels, or 0 for no paper.
    pub bar: u32,
    /// Height of the paper, which reaches past the bar.
    pub height: u32,
    /// Straight sRGB and opacity, as `0xAARRGGBB`.
    pub color: u32,
}

/// Native bar papers for one frame, optionally split around a receding route.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BarFrame {
    /// Status and navigation bar; their colours apply outside the split.
    pub edges: [BarPaper; 2],
    /// Present only when at least one bar intersects a differently coloured route.
    pub split: Option<BarSplit>,
}

impl BarFrame {
    /// Both bars in a single tint each, with no route cutting through them.
    pub fn plain(edges: [BarPaper; 2]) -> Self {
        Self { edges, split: None }
    }
}

/// The part of the window where a route changes the native bar paper.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarSplit {
    /// Presented bounds `[left, top, right, bottom]` in window pixels.
    pub bounds: [f32; 4],
    /// Presented corner radius in pixels.
    pub radius: f32,
    /// Straight ARGB over the route, in status then navigation order.
    pub inside: [u32; 2],
}

/// Device features outside what Rune draws.
pub trait Device: Send + Sync {
    /// Ask Android to open a validated chat link, in a Custom Tab if it goes to a browser.
    #[cfg(target_os = "android")]
    fn open_chat_web_link(&self, url: &str) -> Result<()>;
    /// Return to the system Downloads folder, or let the user choose another. The result
    /// arrives as [`Event::DownloadFolder`].
    fn configure_downloads(&self, system: bool);
    /// Open the store page of a push distributor.
    fn open_distributor_listing(&self);
    /// Open the document picker for `request`. The answer arrives as
    /// [`Event::AttachmentPicked`].
    fn pick_attachment(&self, request: i64) -> Result<()>;
    /// End the pick `request` and any copy it started. Does nothing once it was answered.
    fn cancel_attachment_pick(&self, request: i64);
    /// Lay this paper above the whole app. With `exact`, use the drawn frame's colour and opacity
    /// without starting a fade. Called from the render thread, so it must not wait for Android.
    fn paper_bars(&self, frame: BarFrame, exact: bool);
    /// What blurs the page behind glass, while the system allows blur.
    fn glass_blur(&self) -> GlassBlur {
        GlassBlur::Rune
    }
    /// Start or stop drawing glass for [`GlassBlur::System`]. Called on the UI thread, before
    /// the first frame and with every view.
    fn system_glass(&self, _on: bool) {}
}

/// Platform services the worker needs besides the network.
pub struct Services {
    /// The device SSH identity.
    pub identities: Arc<dyn Identities>,
    /// App-private `HostProfiles` file, or `None` when remotes cannot be saved.
    pub store: Option<PathBuf>,
    /// Remotes given by the launcher (for example `--config/--pin`), listed first, never saved.
    pub fixed: Vec<HostEntry>,
    /// Private directory for upload and download staging files.
    pub cache: PathBuf,
    /// App-private appearance preference file, or `None` when it is not stored.
    pub appearance: Option<PathBuf>,
    /// The platform's downloads, or `None` to ask for a file on each save.
    pub exports: Option<Arc<dyn AttachmentExport>>,
    /// Whether [`Self::exports`] can use the system Downloads without a chosen folder.
    pub system_downloads: bool,
    /// The system clipboard for terminal applications, or `None` to not offer it.
    pub clipboard: Option<Arc<dyn ClipboardPlatform>>,
    /// Whether a usable hardware keyboard is attached at start.
    pub hardware_keyboard: bool,
    /// Push notifications.
    pub push: PushService,
    /// A trusted platform activation that started this process.
    pub initial_alert: Option<PushTap>,
    /// Other device features.
    pub device: Option<Arc<dyn Device>>,
    /// Runs chat widgets, on a device where the app can't start programs for them.
    pub widgets: Option<Arc<dyn Launcher>>,
}

impl Services {
    /// Services of a host with only an identity and a private staging directory.
    pub fn new(identities: Arc<dyn Identities>, cache: PathBuf) -> Self {
        Self {
            identities,
            store: None,
            fixed: Vec::new(),
            cache,
            appearance: None,
            exports: None,
            system_downloads: false,
            clipboard: None,
            hardware_keyboard: false,
            push: PushService::None,
            initial_alert: None,
            device: None,
            widgets: None,
        }
    }
}

/// Resolve `profile` under the device key with `fingerprint`; a changed key fails closed. Blocks.
pub fn endpoint(
    identities: &dyn Identities,
    profile: HostProfile,
    fingerprint: &str,
) -> Result<Endpoint> {
    let (config, pin) = profile.endpoint()?;
    let identity = identities.identity(fingerprint)?;
    Ok(Endpoint {
        config,
        pin,
        identity,
    })
}

/// Receives worker results on the worker thread; implementations forward them to the UI thread.
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// Handle to the transport thread. Commands are queued without blocking.
pub struct Worker {
    commands: mpsc::UnboundedSender<Command>,
}

impl Worker {
    /// Start the transport thread. No connection is opened until a command requests one.
    pub fn spawn(services: Services, sink: Sink) -> std::io::Result<Self> {
        let (commands, queue) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        thread::Builder::new()
            .name("bkpr-rune-transport".into())
            .spawn(move || {
                let local = tokio::task::LocalSet::new();
                local.block_on(&runtime, run(Arc::new(services), sink, queue));
            })?;
        Ok(Self { commands })
    }

    /// Queue a command. Returns false once the transport thread has exited.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }
}

fn describe(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

/// Keep the distinctions the flow acts on.
fn fault(error: &anyhow::Error) -> Fault {
    let kind = if error.chain().any(|cause| cause.is::<SessionRefused>()) {
        FaultKind::Refused
    } else if error.chain().any(|cause| cause.is::<AuthorityChanged>()) {
        FaultKind::Authority
    } else if error.is::<SessionListFailed>() {
        FaultKind::SessionList
    } else if error
        .chain()
        .any(|cause| cause.is::<SshPasswordAvailable>())
    {
        FaultKind::Password
    } else {
        FaultKind::Other
    };
    let message = match kind {
        FaultKind::Refused => error
            .chain()
            .find_map(|cause| cause.downcast_ref::<SessionRefused>())
            .map_or_else(|| describe(error), ToString::to_string),
        // The outermost context says what was refused.
        FaultKind::Password => error.to_string(),
        _ => describe(error),
    };
    Fault { message, kind }
}

/// Run blocking platform work off the transport thread's event loop.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("blocking task failed")?
}

/// Read every remote and report them with whether the store accepts new ones.
async fn report_hosts(services: &Arc<Services>, sink: &Sink) {
    let services = services.clone();
    let writable = services.store.is_some();
    let hosts = blocking(move || hosts::load(services.store.as_deref(), &services.fixed)).await;
    sink(Event::Hosts {
        hosts: hosts.map_err(|error| describe(&error)),
        writable,
    });
}

/// Where a connection leaves its endpoint once discovery succeeds.
type Discovered = Rc<RefCell<Option<Arc<Endpoint>>>>;

/// One remote's connection, from the first attempt until it is disconnected.
struct Slot {
    cancel: Cancellation,
    endpoint: Discovered,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.identity.retire_password_visit();
        }
    }
}

struct PaneWatch {
    generation: u64,
    stop: watch::Sender<bool>,
    input: PaneInputSender,
    clipboard: Rc<ClipboardSender>,
    /// Access of the latest answered clipboard request, revoked when the watch stops.
    answering: Option<ConsentAccess>,
}

impl Drop for PaneWatch {
    fn drop(&mut self) {
        if let Some(access) = self.answering.take() {
            access.revoke();
        }
        self.stop.send_replace(true);
    }
}

struct Approvals {
    stop: watch::Sender<bool>,
    decisions: mpsc::Sender<RoleDecision>,
    /// Access of the latest decision, revoked when the watch stops.
    deciding: Option<ConsentAccess>,
    /// Cleared when the watch is stopped rather than ending by itself.
    eligible: Arc<AtomicBool>,
}

impl Drop for Approvals {
    fn drop(&mut self) {
        self.eligible.store(false, Ordering::Release);
        if let Some(access) = self.deciding.take() {
            access.revoke();
        }
        self.stop.send_replace(true);
    }
}

#[derive(Default)]
struct State {
    remotes: HashMap<String, Slot>,
    pane: Option<(String, PaneWatch)>,
    channel: Option<(String, watch::Sender<bool>)>,
    usage: Option<(String, watch::Sender<bool>)>,
    approvals: HashMap<(String, String), Approvals>,
    /// Dropping it withdraws the running notification job.
    push: Option<oneshot::Sender<()>>,
    clipboard_busy: Arc<AtomicBool>,
    staging_busy: Arc<AtomicBool>,
    /// Whether chat widgets can run here, for the agents of every watched session.
    widgets: watch::Sender<bool>,
}

impl State {
    fn stop_pane(&mut self) {
        self.pane = None;
    }

    fn stop_chat(&mut self) {
        if let Some((_, previous)) = self.channel.take() {
            previous.send_replace(true);
        }
    }

    fn stop_usage(&mut self) {
        if let Some((_, previous)) = self.usage.take() {
            previous.send_replace(true);
        }
    }

    fn disconnect(&mut self, remote: &str) {
        self.remotes.remove(remote);
        if self.pane.as_ref().is_some_and(|(owner, _)| owner == remote) {
            self.stop_pane();
        }
        if self
            .channel
            .as_ref()
            .is_some_and(|(owner, _)| owner == remote)
        {
            self.stop_chat();
        }
        if self
            .usage
            .as_ref()
            .is_some_and(|(owner, _)| owner == remote)
        {
            self.stop_usage();
        }
        self.approvals.retain(|(owner, _), _| owner != remote);
    }

    fn stop_all(&mut self) {
        let remotes: Vec<String> = self.remotes.keys().cloned().collect();
        for remote in remotes {
            self.disconnect(&remote);
        }
        self.stop_pane();
        self.stop_chat();
        self.stop_usage();
        self.push = None;
    }

    fn endpoint(&self, remote: &str) -> Option<Arc<Endpoint>> {
        self.remotes.get(remote)?.endpoint.borrow().clone()
    }
}

/// Work on the device key or the saved remotes.
type SetupWork = Pin<Box<dyn Future<Output = ()>>>;

/// Does [`SetupWork`] one piece at a time, in the order it was asked for, while other commands
/// go on.
struct Setup {
    work: mpsc::UnboundedSender<SetupWork>,
    task: tokio::task::JoinHandle<()>,
}

impl Setup {
    fn start() -> Self {
        let (work, mut queued) = mpsc::unbounded_channel::<SetupWork>();
        let task = tokio::task::spawn_local(async move {
            while let Some(work) = queued.recv().await {
                work.await;
            }
        });
        Self { work, task }
    }

    fn queue(&self, work: impl Future<Output = ()> + 'static) {
        // The receiver only goes with the thread.
        let _ = self.work.send(Box::pin(work));
    }

    /// Finish everything queued, such as a save.
    async fn finish(self) {
        drop(self.work);
        let _ = self.task.await;
    }
}

async fn run(services: Arc<Services>, sink: Sink, mut queue: mpsc::UnboundedReceiver<Command>) {
    let mut state = State::default();
    let setup = Setup::start();
    let appearance_saves = Arc::new(AtomicU64::new(0));
    let appearance_lock = Arc::new(Mutex::new(()));
    while let Some(command) = queue.recv().await {
        let sink = sink.clone();
        match command {
            Command::LoadSetup => {
                let services = services.clone();
                setup.queue(async move {
                    let identities = services.identities.clone();
                    sink(Event::KeyCreatable(identities.can_create()));
                    let key = blocking(move || identities.load()).await;
                    sink(Event::Key(key.map_err(|error| KeyError::from_load(&error))));
                    report_hosts(&services, &sink).await;
                });
            }
            Command::FindWidgetPrograms => {
                if let Some(launcher) = services.widgets.clone() {
                    let programs = Arc::new(Programs::launched(launcher));
                    state.widgets.send_replace(true);
                    sink(Event::WidgetPrograms(Support::Ready(programs)));
                    continue;
                }
                let cache = services.cache.join("widget-gpu");
                let report = state.widgets.clone();
                tokio::task::spawn_local(async move {
                    let support =
                        blocking(move || Ok(bkpr_widget_client::probe(Some(cache)))).await;
                    let support = support.unwrap_or(Support::Missing);
                    report.send_replace(matches!(support, Support::Ready(_)));
                    sink(Event::WidgetPrograms(support));
                });
            }
            Command::CreateKey => {
                let identities = services.identities.clone();
                setup.queue(async move {
                    let key = blocking(move || identities.create().map(Some)).await;
                    sink(Event::Key(
                        key.map_err(|error| KeyError::Unavailable(describe(&error))),
                    ));
                });
            }
            Command::ForgetKey => {
                let services = services.clone();
                setup.queue(async move {
                    let store = services.store.clone();
                    let identities = services.identities.clone();
                    let result = blocking(move || {
                        if let Some(store) = store {
                            hosts::apply(&store, Change::ClearPreferences)
                                .context("Could not clear saved preferences")?;
                        }
                        identities.forget()
                    })
                    .await;
                    sink(Event::KeyForgotten(
                        result.map_err(|error| describe(&error)),
                    ));
                    report_hosts(&services, &sink).await;
                });
            }
            Command::SaveAppearance(appearance) => {
                let Some(path) = services.appearance.clone() else {
                    continue;
                };
                // Saves run on the blocking pool; only the latest request writes, so an older
                // one finishing late cannot overwrite a newer choice.
                let ticket = appearance_saves.fetch_add(1, Ordering::SeqCst) + 1;
                let (saves, latest, lock, sink) = (
                    appearance_saves.clone(),
                    appearance_saves.clone(),
                    appearance_lock.clone(),
                    sink.clone(),
                );
                tokio::task::spawn_local(async move {
                    let result = blocking(move || {
                        let _guard = lock
                            .lock()
                            .map_err(|_| anyhow::anyhow!("appearance lock poisoned"))?;
                        if latest.load(Ordering::SeqCst) != ticket {
                            return Ok(());
                        }
                        appearance.save(&path)
                    })
                    .await;
                    // A newer save reports for itself.
                    if saves.load(Ordering::SeqCst) == ticket {
                        sink(Event::AppearanceSaved(
                            result.map_err(|error| describe(&error)),
                        ));
                    }
                });
            }
            Command::Store { generation, change } => {
                let services = services.clone();
                setup.queue(async move {
                    let store = services.store.clone();
                    let result = blocking(move || match store {
                        Some(store) => hosts::apply(&store, change),
                        None => hosts::unavailable(),
                    })
                    .await;
                    sink(Event::Stored {
                        generation,
                        result: result.map_err(|error| describe(&error)),
                    });
                    report_hosts(&services, &sink).await;
                });
            }
            Command::Probe {
                remote,
                generation,
                address,
            } => {
                tokio::task::spawn_local(async move {
                    let result = discover_host_key(&address).await.map(|key| HostKey {
                        pin_line: key.pin_line,
                        fingerprint: key.fingerprint,
                    });
                    sink(Event::Probed {
                        remote,
                        generation,
                        result: result.map_err(|error| describe(&error)),
                    });
                });
            }
            Command::Connect {
                generation,
                host,
                fingerprint,
                password,
                install,
                cancel,
            } => {
                state.disconnect(&host.id);
                if cancel.is_cancelled() {
                    continue;
                }
                let discovered = Discovered::default();
                state.remotes.insert(
                    host.id.clone(),
                    Slot {
                        cancel: cancel.clone(),
                        endpoint: discovered.clone(),
                    },
                );
                let identities = services.identities.clone();
                let remote = host.id.clone();
                let (built, endpoint) = oneshot::channel();
                let wanted = cancel.clone();
                // In turn, so that it never uses a key that is being deleted.
                setup.queue(async move {
                    if wanted.is_cancelled() {
                        return;
                    }
                    let build =
                        move || self::endpoint(identities.as_ref(), host.profile, &fingerprint);
                    let _ = built.send(blocking(build).await);
                });
                // The endpoint is published once discovery succeeds; commands for this remote
                // only arrive after the model saw that success.
                tokio::task::spawn_local(connect(
                    Connection {
                        remote,
                        generation,
                        endpoint,
                        password,
                        install,
                        cancel,
                        discovered,
                    },
                    sink,
                ));
            }
            Command::Disconnect(remote) => state.disconnect(&remote),
            Command::StopUsage => state.stop_usage(),
            Command::StopPane => state.stop_pane(),
            Command::StopChat => state.stop_chat(),
            Command::StopApprovals { remote, session_id } => {
                state.approvals.remove(&(remote, session_id));
            }
            Command::StopAll => state.stop_all(),
            Command::Adopt { remote, endpoint } => {
                state.disconnect(&remote);
                state.remotes.insert(
                    remote,
                    Slot {
                        cancel: Cancellation::new(),
                        endpoint: Rc::new(RefCell::new(Some(endpoint))),
                    },
                );
            }
            Command::Push(job) => {
                let (withdraw, withdrawn) = oneshot::channel();
                state.push = Some(withdraw);
                tokio::task::spawn_local(run_job(job, withdrawn, sink));
            }
            Command::StopPush => state.push = None,
            Command::VerifyAlert { id, job, cancel } => {
                if cancel.is_cancelled() {
                    continue;
                }
                let runtime = tokio::runtime::Handle::current();
                tokio::task::spawn_local(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => None,
                                result = job.run() => Some(result),
                            }
                        })
                    })
                    .await;
                    if let Some(result) =
                        result.unwrap_or_else(|_| Some(Err(TAP_UNAVAILABLE.into())))
                    {
                        sink(Event::AlertVerified(id, result));
                    }
                });
            }
            Command::PollPairing { host, generation } => {
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(PAIRING_POLL).await;
                    sink(Event::PairingDue { host, generation });
                });
            }
            Command::ConfigureDownloads { system } => {
                if let Some(device) = &services.device {
                    device.configure_downloads(system);
                }
            }
            Command::PickAttachment { request, cancel } => {
                if cancel.is_cancelled() {
                    continue;
                }
                let picking = match &services.device {
                    Some(device) => device.pick_attachment(request).map(|()| device.clone()),
                    None => Err(anyhow::anyhow!("not available on this device")),
                };
                match picking {
                    Ok(device) => {
                        // The chat cancels every pick it no longer waits for, answered or not.
                        tokio::task::spawn_local(async move {
                            cancel.cancelled().await;
                            device.cancel_attachment_pick(request);
                        });
                    }
                    Err(error) => sink(Event::AttachmentPicked {
                        request,
                        file: Err(describe(&error)),
                    }),
                }
            }
            Command::OpenDistributorListing => {
                if let Some(device) = &services.device {
                    device.open_distributor_listing();
                }
            }
            command => connected(command, &mut state, sink, &services),
        }
    }
    state.stop_all();
    setup.finish().await;
}

struct Connection {
    remote: String,
    generation: u64,
    /// The endpoint under the device key, once read.
    endpoint: oneshot::Receiver<Result<Endpoint>>,
    password: Option<String>,
    install: bool,
    cancel: Cancellation,
    discovered: Discovered,
}

/// Connect until the connection is cancelled. A cancelled key installation may or may not have
/// reached the server; it is never tried again.
async fn connect(connection: Connection, sink: Sink) {
    let (cancel, discovered) = (connection.cancel.clone(), connection.discovered.clone());
    tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        () = establish(connection, sink) => {}
    }
    let endpoint = discovered.borrow().clone();
    if let Some(endpoint) = endpoint.filter(|endpoint| endpoint.identity.uses_visit_password()) {
        cancel.cancelled().await;
        endpoint.identity.retire_password_visit();
    }
}

/// Sign in, find the sessions and publish the endpoint. Only discovery is retried.
async fn establish(connection: Connection, sink: Sink) {
    let Connection {
        remote,
        generation,
        endpoint,
        password,
        install,
        cancel,
        discovered,
    } = connection;
    let report = |status: Discovery| {
        if !cancel.is_cancelled() {
            sink(Event::Discovery {
                remote: remote.clone(),
                generation,
                status,
            });
        }
    };
    let Ok(built) = endpoint.await else {
        return;
    };
    let Endpoint {
        config,
        pin,
        identity: key,
    } = match built {
        Ok(built) => built,
        Err(error) => {
            let kind = if error.chain().any(|cause| cause.is::<AuthorityChanged>()) {
                FaultKind::Authority
            } else {
                FaultKind::Other
            };
            report(Discovery::Failed(Fault {
                message: format!(
                    "Saved SSH endpoint or credential unavailable: {}",
                    describe(&error)
                ),
                kind,
            }));
            return;
        }
    };
    let mut visit = false;
    let identity = match (password, install) {
        (Some(password), true) => {
            report(Discovery::Connecting("Signing in to SSH…".into()));
            let enrolled = tokio::time::timeout(
                ENROLL_DEADLINE,
                enroll_ssh_key(&config, &pin, &key, password),
            )
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "timed out; the key may or may not have been installed"
                ))
            });
            if let Err(error) = enrolled {
                report(Discovery::Failed(Fault::other(describe(&error))));
                return;
            }
            key
        }
        (Some(password), false) => match UserIdentity::password_for_visit(password) {
            Ok(identity) => {
                visit = true;
                identity
            }
            Err(error) => {
                report(Discovery::Failed(Fault::other(describe(&error))));
                return;
            }
        },
        (None, _) => key,
    };
    let endpoint = Endpoint {
        config,
        pin,
        identity,
    };
    let mut attempt = 0;
    loop {
        report(Discovery::Connecting(if attempt == 0 {
            "Reading sessions…".into()
        } else {
            format!("Retry {attempt} of {}…", BACKOFF.len())
        }));
        let result = list_existing_sessions(
            &endpoint.config,
            &endpoint.pin,
            &endpoint.identity,
            DEADLINE,
        )
        .await;
        if cancel.is_cancelled() {
            return;
        }
        match result {
            Ok(sessions) => {
                discovered.replace(Some(Arc::new(endpoint)));
                report(Discovery::Connected(sessions));
                return;
            }
            Err(error) => {
                let fault = fault(&error);
                let terminal = visit || fault.kind != FaultKind::Other;
                if terminal || attempt >= BACKOFF.len() {
                    report(Discovery::Failed(fault));
                    return;
                }
                let wait = BACKOFF[attempt];
                report(Discovery::Retrying(format!(
                    "{} · Retrying in {wait}s",
                    fault.message
                )));
                tokio::time::sleep(Duration::from_secs(wait)).await;
                attempt += 1;
            }
        }
    }
}

/// Run a notification job to its end unless it is withdrawn first.
async fn run_job(job: Job, withdrawn: oneshot::Receiver<()>, sink: Sink) {
    // The job calls the device's connector, which blocks; the network stays on this runtime.
    let runtime = tokio::runtime::Handle::current();
    let finished = tokio::task::spawn_blocking(move || {
        runtime.block_on(async {
            tokio::select! {
                biased;
                _ = withdrawn => None,
                completion = job.run() => Some(completion),
            }
        })
    })
    .await;
    match finished {
        Ok(Some(completion)) => sink(Event::Push(Some(completion))),
        Ok(None) => {}
        Err(_) => sink(Event::Push(None)),
    }
}

/// Holds its flag until the blocking work it moves into really ended, even after its request did.
struct Busy(Arc<AtomicBool>);

impl Busy {
    /// Raise `flag`, unless earlier work still holds it.
    fn claim(flag: &Arc<AtomicBool>) -> Option<Self> {
        (!flag.swap(true, Ordering::AcqRel)).then(|| Self(flag.clone()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One clipboard request the user answered.
struct ClipboardRequest {
    sender: Rc<ClipboardSender>,
    pending: Arc<ClipboardPending>,
    /// Revoked as soon as the pane or the foreground is lost.
    access: ConsentAccess,
    /// The platform and its busy flag when the user allowed the request.
    approved: Option<(Arc<dyn ClipboardPlatform>, Busy)>,
}

impl ClipboardRequest {
    /// Perform and send the answer exactly once. Returns what to tell the user.
    async fn answer(self) -> Option<String> {
        let access = self.access.clone();
        let mut current = self.sender.pending();
        let id = self.pending.request_id.clone();
        let withdrawn = async {
            let shown = |pending: &Option<Arc<ClipboardPending>>| {
                pending
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == id)
            };
            // An error means the watch ended.
            let _ = current.wait_for(|pending| !shown(pending)).await;
            access.revoke();
            std::future::pending::<Option<String>>().await
        };
        let answered = tokio::time::timeout(CLIPBOARD_DEADLINE, async {
            tokio::select! {
                notice = self.send(access.clone()) => notice,
                never = withdrawn => never,
            }
        })
        .await;
        answered.unwrap_or_else(|_| {
            access.revoke();
            Some(CLIPBOARD_TIMED_OUT.into())
        })
    }

    async fn send(self, access: ConsentAccess) -> Option<String> {
        let Self {
            sender,
            pending,
            approved,
            ..
        } = self;
        let (response, notice) = match approved {
            None => (ClipboardResponse::denied(), None),
            Some((platform, busy)) => {
                let (request, access) = (pending.clone(), access.clone());
                clipboard_outcome(
                    blocking(move || {
                        let _busy = busy;
                        ensure!(
                            access.is_current(),
                            "clipboard access revoked before OS operation"
                        );
                        let result = platform.perform(&request.request, &access);
                        ensure!(
                            access.is_current(),
                            "clipboard access revoked during OS operation"
                        );
                        result
                    })
                    .await,
                )
            }
        };
        let (receipt, outcome) = oneshot::channel();
        if let Err(error) = sender.try_send(ClipboardDecision {
            pending,
            access,
            response,
            receipt,
        }) {
            return Some(format!("Clipboard response was not sent: {error:#}"));
        }
        match outcome
            .await
            .context("clipboard response outcome unconfirmed")
            .and_then(|outcome| outcome)
        {
            Ok(()) => notice,
            Err(error) => Some(clipboard_unconfirmed(&error)),
        }
    }
}

/// Commands that run against a connected remote.
fn connected(command: Command, state: &mut State, sink: Sink, services: &Arc<Services>) {
    let remote = match &command {
        Command::ListSessions { remote, .. }
        | Command::Summary { remote, .. }
        | Command::OpenSession { remote, .. }
        | Command::ListManagedHarnesses { remote, .. }
        | Command::CreateAgent { remote, .. }
        | Command::Create { remote, .. }
        | Command::WatchUsage { remote, .. }
        | Command::WatchPane { remote, .. }
        | Command::ListChannels { remote, .. }
        | Command::FindChannel { remote, .. }
        | Command::WatchApprovals { remote, .. }
        | Command::Decide { remote, .. } => Some(remote.clone()),
        Command::WatchChannel { at, .. }
        | Command::History { at, .. }
        | Command::ChannelMembers { at, .. }
        | Command::Upload { at, .. }
        | Command::Post { at, .. }
        | Command::ResolveQuestion { at, .. }
        | Command::CheckQuestion { at, .. }
        | Command::Image { at, .. }
        | Command::Script { at, .. }
        | Command::Save { at, .. } => Some(at.remote.clone()),
        _ => None,
    };
    let endpoint = remote.as_deref().and_then(|remote| state.endpoint(remote));
    match command {
        Command::PaneInput {
            generation,
            input,
            submit,
        } => {
            let Some((_, active)) = state
                .pane
                .as_ref()
                .filter(|(_, pane)| pane.generation == generation)
            else {
                sink(Event::InputRefused(
                    generation,
                    bkpr_foreground_transport::PaneInputSubmitError::Closed,
                    submit,
                ));
                return;
            };
            match active.input.try_send(input) {
                Ok(receipt) => {
                    tokio::task::spawn_local(async move {
                        // Losing the receipt of admitted input doesn't prove it was not sent.
                        let outcome = receipt.await.unwrap_or(PaneInputOutcome::Unknown);
                        sink(Event::Input(generation, outcome, submit));
                    });
                }
                Err(error) => sink(Event::InputRefused(generation, error, submit)),
            }
            return;
        }
        Command::Clipboard {
            generation,
            pending,
            approve,
            access,
        } => {
            let Some((_, active)) = state
                .pane
                .as_mut()
                .filter(|(_, pane)| pane.generation == generation)
            else {
                return;
            };
            let approved = match services.clipboard.clone().filter(|_| approve) {
                Some(platform) => {
                    let Some(busy) = Busy::claim(&state.clipboard_busy) else {
                        sink(Event::ClipboardAnswered(generation, ClipboardAnswer::Busy));
                        return;
                    };
                    Some((platform, busy))
                }
                None => None,
            };
            active.answering = Some(access.clone());
            let request = ClipboardRequest {
                sender: active.clipboard.clone(),
                pending,
                access,
                approved,
            };
            tokio::task::spawn_local(async move {
                let notice = request.answer().await;
                sink(Event::ClipboardAnswered(
                    generation,
                    ClipboardAnswer::Finished(notice),
                ));
            });
            return;
        }
        Command::Viewport {
            generation,
            size,
            activate,
        } => {
            if let Some((_, active)) = state
                .pane
                .as_ref()
                .filter(|(_, pane)| pane.generation == generation)
            {
                let _ = active.input.set_viewport(size);
                if activate {
                    active.input.activate_viewport();
                }
            }
            return;
        }
        _ => {}
    }
    let Some(endpoint) = endpoint else {
        not_connected(command, &sink);
        return;
    };
    match command {
        Command::ListSessions { remote, generation } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = list_existing_sessions(config, pin, identity, DEADLINE).await;
                sink(Event::Sessions {
                    remote,
                    generation,
                    result: result.map_err(|error| fault(&error)),
                });
            });
        }
        Command::Summary {
            remote,
            generation,
            session,
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result =
                    list_existing_panes(config, pin, identity, &session, None, DEADLINE).await;
                sink(Event::Summary {
                    remote,
                    generation,
                    session_id: session.session_id,
                    result: result.map_err(|error| fault(&error)),
                });
            });
        }
        Command::OpenSession {
            generation,
            session,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result =
                    list_existing_panes(config, pin, identity, &session, None, DEADLINE).await;
                sink(Event::Catalog {
                    generation,
                    result: result.map_err(|error| fault(&error)),
                });
            });
        }
        Command::ListManagedHarnesses {
            generation,
            session,
            cancel,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    result = list_managed_harnesses(config, pin, identity, &session, DEADLINE) =>
                        result.map_err(|error| fault(&error)),
                };
                sink(Event::ManagedHarnesses { generation, result });
            });
        }
        Command::CreateAgent {
            generation,
            session,
            workspace,
            kind,
            cancel,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let outcome = create_agent(
                    config,
                    pin,
                    identity,
                    &session,
                    &workspace,
                    kind,
                    CREATION_SIZE,
                    DEADLINE,
                    cancel.cancelled(),
                )
                .await;
                sink(Event::Created {
                    generation,
                    outcome,
                });
            });
        }
        Command::Create {
            generation,
            session,
            workspace,
            name,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let outcome = create_shell(
                    config,
                    pin,
                    identity,
                    &session,
                    workspace.as_deref(),
                    name,
                    CREATION_SIZE,
                    DEADLINE,
                    std::future::pending(),
                )
                .await;
                sink(Event::Created {
                    generation,
                    outcome,
                });
            });
        }
        Command::WatchUsage {
            remote,
            generation,
            session,
        } => {
            state.stop_usage();
            let (stop, stopped) = watch::channel(false);
            state.usage = Some((remote, stop));
            let (updates, mut received) = mpsc::channel::<UsageView>(1);
            let forward = sink.clone();
            tokio::task::spawn_local(async move {
                while let Some(view) = received.recv().await {
                    forward(Event::Usage {
                        generation,
                        result: Ok(view),
                    });
                }
            });
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = watch_usage(config, pin, identity, &session, stopped, updates).await;
                sink(Event::Usage {
                    generation,
                    result: Err(match result {
                        Ok(()) => "Usage subscription ended".into(),
                        Err(error) => format!("Usage unavailable: {}", describe(&error)),
                    }),
                });
            });
        }
        Command::WatchPane {
            remote,
            generation,
            session,
            pane_id,
        } => {
            state.stop_pane();
            let (stop, stopped) = watch::channel(false);
            let (scenes, mut received) = mpsc::channel::<PaneScene>(1);
            let (input, commands) = pane_input_channel();
            let (clipboard, requests) = clipboard_channel();
            // Only a platform that can serve requests may be offered them.
            let commands = match &services.clipboard {
                Some(_) => commands.with_clipboard(requests),
                None => commands,
            };
            let mut pending = clipboard.pending();
            let mut running = input.running();
            state.pane = Some((
                remote,
                PaneWatch {
                    generation,
                    stop,
                    input,
                    clipboard: Rc::new(clipboard),
                    answering: None,
                },
            ));
            let forward = sink.clone();
            tokio::task::spawn_local(async move {
                while pending.changed().await.is_ok() {
                    let request = pending.borrow_and_update().clone();
                    forward(Event::ClipboardRequested(generation, request));
                }
            });
            let forward = sink.clone();
            tokio::task::spawn_local(async move {
                while let Some(scene) = received.recv().await {
                    forward(Event::Scene(generation, scene));
                }
            });
            let forward = sink.clone();
            tokio::task::spawn_local(async move {
                loop {
                    let value = *running.borrow_and_update();
                    forward(Event::Running(generation, value));
                    if running.changed().await.is_err() {
                        break;
                    }
                }
            });
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = watch_existing_with_input(
                    config, pin, identity, session, pane_id, stopped, scenes, commands,
                )
                .await;
                sink(Event::PaneEnded(
                    generation,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::ListChannels {
            generation,
            session,
            workspace,
            after,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = list_workspace_channels(
                    config, pin, identity, &session, &workspace, after, DEADLINE,
                )
                .await;
                sink(Event::Channels(
                    generation,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::FindChannel {
            generation,
            session,
            workspace,
            channel,
            after,
            ..
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = find_workspace_channel(
                    config,
                    pin,
                    identity,
                    &session,
                    &workspace,
                    &channel,
                    Some(after),
                    DEADLINE,
                )
                .await;
                sink(Event::ChannelFound(
                    generation,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::WatchChannel {
            at,
            generation,
            retained,
        } => {
            state.stop_chat();
            let (stop, stopped) = watch::channel(false);
            state.channel = Some((at.remote, stop));
            let (transcript, mut received) = mpsc::channel::<ChannelUpdate>(1);
            let (roster, mut roster_changed) = watch::channel(());
            let (channels, mut channels_changed) = watch::channel(None);
            let forward = sink.clone();
            tokio::task::spawn_local(async move {
                let mut roster_open = true;
                let mut channels_open = true;
                loop {
                    tokio::select! {
                        changed = roster_changed.changed(), if roster_open => {
                            roster_open = changed.is_ok();
                            if roster_open {
                                forward(Event::ChannelRoster(generation));
                            }
                        }
                        changed = channels_changed.changed(), if channels_open => {
                            channels_open = changed.is_ok();
                            if channels_open {
                                let channels = channels_changed.borrow_and_update().clone();
                                forward(Event::WorkspaceChannels(generation, channels));
                            }
                        }
                        update = received.recv() => {
                            let Some(update) = update else { break };
                            forward(Event::Channel(generation, update));
                        }
                    }
                }
            });
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = watch_channel(
                    config,
                    pin,
                    identity,
                    &at.session,
                    &at.channel,
                    retained,
                    stopped,
                    ChannelWatchUpdates {
                        transcript,
                        roster,
                        channels,
                    },
                )
                .await;
                sink(Event::ChannelEnded(
                    generation,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::History {
            at,
            generation,
            bound,
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let result = read_channel_history(
                    config,
                    pin,
                    identity,
                    &at.session,
                    &at.channel,
                    bound,
                    DEADLINE,
                )
                .await;
                sink(Event::History(
                    generation,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::ChannelMembers {
            at,
            request,
            cancel,
        } => {
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                let read =
                    read_channel_roster(config, pin, identity, &at.session, &at.channel, DEADLINE);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {},
                    names = read => sink(Event::ChannelMembers(request, names.ok())),
                }
            });
        }
        Command::Upload {
            at,
            request,
            file,
            name,
            mime,
            cancel,
        } => {
            let cache = services.cache.clone();
            let staging = state.staging_busy.clone();
            tokio::task::spawn_local(async move {
                let result = async {
                    let staged = Staged::copy_of(file, &cache, &cancel, &staging).await?;
                    upload(&endpoint, &at, &staged, &name, &mime, &cancel).await
                }
                .await
                .map_err(|error| fault(&error));
                sink(Event::Uploaded {
                    at,
                    request,
                    result,
                });
            });
        }
        Command::Post {
            at,
            request,
            post,
            cancel,
        } => {
            tokio::task::spawn_local(async move {
                let outcome = publish(&endpoint, &at, post, &cancel).await;
                sink(Event::Posted {
                    remote: at.remote,
                    request,
                    outcome,
                });
            });
        }
        Command::ResolveQuestion {
            at,
            request,
            post,
            decision,
            key,
            cancel,
        } => {
            tokio::task::spawn_local(async move {
                let outcome = resolve_question(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &at.session,
                    &at.channel,
                    &post,
                    decision,
                    key,
                    DEADLINE,
                    cancel.cancelled(),
                )
                .await;
                sink(Event::QuestionResolved {
                    remote: at.remote,
                    request,
                    outcome,
                });
            });
        }
        Command::CheckQuestion { at, request, post } => {
            tokio::task::spawn_local(async move {
                let result = read_question_form(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &at.session,
                    &at.channel,
                    &post,
                    DEADLINE,
                )
                .await;
                sink(Event::QuestionChecked {
                    remote: at.remote,
                    request,
                    result: result.map_err(|error| fault(&error)),
                });
            });
        }
        Command::Image {
            at,
            key,
            attempt,
            cancel,
        } => {
            tokio::task::spawn_local(async move {
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(LoadError::transient("Image load cancelled.")),
                    result = image(&endpoint, &at, &key) => result,
                };
                sink(Event::Image(key, attempt, result));
            });
        }
        Command::Script { at, request } => {
            tokio::task::spawn_local(async move {
                let result = tokio::select! {
                    biased;
                    () = request.cancel.cancelled() => return,
                    result = script(&endpoint, &at, &request) => result,
                };
                sink(Event::Script(
                    request.run,
                    result.map_err(|error| fault(&error)),
                ));
            });
        }
        Command::Save {
            request,
            at,
            key,
            name,
            destination,
            cancel,
        } => {
            let destination = match (destination, &services.exports) {
                (Some(file), _) => Destination::Picked(file),
                (None, Some(exports)) => Destination::Platform(exports.clone(), name),
                (None, None) => {
                    let error = "Saving files is not available on this device.";
                    sink(Event::Saved(request, Err(Fault::other(error))));
                    return;
                }
            };
            let cache = services.cache.clone();
            tokio::task::spawn_local(async move {
                let attachment = AttachmentId(key.attachment);
                let result =
                    match save(&endpoint, &at, attachment, destination, &cancel, &cache).await {
                        Ok(false) => return,
                        Ok(true) => Ok(()),
                        Err(error) => Err(fault(&error)),
                    };
                sink(Event::Saved(request, result));
            });
        }
        Command::WatchApprovals {
            remote,
            generation,
            session,
        } => {
            let key = (remote.clone(), session.session_id.clone());
            if state.approvals.contains_key(&key) {
                return;
            }
            let (stop, stopped) = watch::channel(false);
            let (decisions, decided) = mpsc::channel::<RoleDecision>(1);
            let eligible = Arc::new(AtomicBool::new(true));
            state.approvals.insert(
                key,
                Approvals {
                    stop,
                    decisions,
                    deciding: None,
                    eligible: eligible.clone(),
                },
            );
            let (updates, mut received) = mpsc::channel::<Vec<RoleApproval>>(1);
            let session_id = session.session_id.clone();
            let widgets = state.widgets.subscribe();
            tokio::task::spawn_local(async move {
                let Endpoint {
                    config,
                    pin,
                    identity,
                } = &*endpoint;
                // Approval watches end with their session; nothing reconnects them implicitly.
                let watched = watch_role_approvals(
                    config, pin, identity, &session, stopped, updates, decided, widgets,
                );
                let forward = async {
                    while let Some(approvals) = received.recv().await {
                        sink(Event::Approvals {
                            remote: remote.clone(),
                            session_id: session_id.clone(),
                            generation,
                            approvals,
                        });
                    }
                };
                let (ended, ()) = tokio::join!(watched, forward);
                if eligible.load(Ordering::Acquire) {
                    sink(Event::ApprovalsEnded {
                        remote,
                        session_id,
                        generation,
                        error: ended.err().map(|error| format!("{error:#}")),
                    });
                }
            });
        }
        Command::Decide {
            remote,
            session_id,
            approval,
            approve,
            access,
        } => {
            let Some(watch) = state.approvals.get_mut(&(remote, session_id)) else {
                sink(Event::Decided(Err(
                    "This request is no longer available.".into()
                )));
                return;
            };
            let decisions = watch.decisions.clone();
            watch.deciding = Some(access.clone());
            tokio::task::spawn_local(async move {
                let (receipt, outcome) = oneshot::channel();
                let decision = RoleDecision {
                    approval: *approval,
                    approve,
                    access,
                    receipt,
                };
                let result = match decisions.send(decision).await {
                    Ok(()) => outcome
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("The decision was not confirmed.")))
                        .map_err(|error| describe(&error)),
                    Err(_) => Err("This request is no longer available.".into()),
                };
                sink(Event::Decided(result));
            });
        }
        _ => {}
    }
}

/// Post once; nothing is retried.
async fn publish(
    endpoint: &Endpoint,
    at: &ChannelRef,
    post: PostRequest,
    cancel: &Cancellation,
) -> PostOutcome {
    let key = match new_post_key() {
        Ok(key) => key,
        Err(error) => return PostOutcome::Rejected(describe(&error)),
    };
    post_channel(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        &at.session,
        &at.channel,
        post.text,
        post.attachments,
        post.attachment_spans,
        post.mentions,
        key,
        DEADLINE,
        cancel.cancelled(),
    )
    .await
}

/// Upload one picked file.
async fn upload(
    endpoint: &Endpoint,
    at: &ChannelRef,
    staged: &Staged,
    name: &str,
    mime: &str,
    cancel: &Cancellation,
) -> Result<AttachmentDescriptor> {
    upload_channel_file(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        &at.session,
        &at.channel,
        staged.path(),
        name,
        mime,
        new_post_key()?,
        TRANSFER_DEADLINE,
        cancel.cancelled(),
    )
    .await
}

/// A file the transport can read by path.
enum Staged {
    /// The picked file itself, which stays the user's.
    Original(PathBuf),
    /// A private copy, removed when dropped.
    Copy(PathBuf),
}

impl Staged {
    /// Make `source` readable by path. Only one document is copied at a time: a provider that
    /// never answers would otherwise hold another thread for every attempt.
    async fn copy_of(
        source: UploadSource,
        cache: &Path,
        cancel: &Cancellation,
        staging: &Arc<AtomicBool>,
    ) -> Result<Self> {
        // Only Android has another source.
        #[cfg_attr(
            not(target_os = "android"),
            expect(clippy::infallible_destructuring_match)
        )]
        let file = match source {
            UploadSource::File(file) => file,
            #[cfg(target_os = "android")]
            UploadSource::Staged(picked) => return Ok(Self::Copy(picked.keep().0)),
        };
        if let Some(path) = file.path() {
            return Ok(Self::Original(path.to_owned()));
        }
        let staged = Self::Copy(cache.join(format!("upload-{}", new_post_key()?)));
        let busy = Busy::claim(staging).context(STAGING_BUSY)?;
        let wanted = cancel.clone();
        // The copy owns the staged file, so one that ends after its cancellation still removes it.
        let copy = blocking(move || {
            let _busy = busy;
            let mut reader = file.reader().context("opening the picked file")?;
            let mut writer = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(staged.path())
                .context("staging the upload")?;
            copy_bounded(&mut reader, &mut writer, MAX_ATTACHMENT_BYTES, &wanted)?;
            Ok(staged)
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => bail!(UPLOAD_CANCELLED),
            staged = copy => staged,
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Original(path) | Self::Copy(path) => path,
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Self::Copy(path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

const UPLOAD_CANCELLED: &str = "upload cancelled";
const STAGING_BUSY: &str = "An earlier file is still being read. Try again once it has finished.";

/// Copy all of `reader`, which may be endless, unless it exceeds `limit` bytes or is cancelled.
fn copy_bounded(
    reader: &mut impl Read,
    writer: &mut impl Write,
    limit: u64,
    cancel: &Cancellation,
) -> Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let mut copied = 0;
    loop {
        ensure!(!cancel.is_cancelled(), UPLOAD_CANCELLED);
        let read = match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("copying the picked file"),
        };
        copied += read as u64;
        ensure!(
            copied <= limit,
            "the file is larger than {} MiB",
            limit / (1024 * 1024)
        );
        writer
            .write_all(&buffer[..read])
            .context("staging the upload")?;
    }
}

/// Read a widget's script under the current channel access, if it is still the posted file.
/// Nothing is read for a host that can't run it any more.
async fn script(endpoint: &Endpoint, at: &ChannelRef, request: &ScriptRequest) -> Result<String> {
    let (programs, posted) = (request.programs.clone(), &request.posted);
    blocking(move || programs.check()).await?;
    let read = read_attachment(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        &at.session,
        &at.channel,
        posted.id.clone(),
        DEADLINE,
        bkpr_widget_client::MAX_SOURCE_BYTES.into(),
    )
    .await?;
    bkpr_widget_client::source(posted, &read.found, read.bytes)
}

/// Read one attachment image and decode it off the transport thread.
async fn image(
    endpoint: &Endpoint,
    at: &ChannelRef,
    key: &Key,
) -> Result<Option<Raster<Pixels>>, LoadError> {
    let Endpoint {
        config,
        pin,
        identity,
    } = endpoint;
    let attachment = AttachmentId(key.attachment.clone());
    let (width, height, rgba) = if key.full {
        let original = read_attachment(
            config,
            pin,
            identity,
            &at.session,
            &at.channel,
            attachment,
            ORIGINAL_DEADLINE,
            MAX_SOURCE_BYTES,
        )
        .await
        .map_err(|error| LoadError::from_transport("Could not load image", error))?;
        if !original.mime_type.eq_ignore_ascii_case("image/png") {
            return Err(LoadError::permanent(
                "Original attachment is not a PNG image.",
            ));
        }
        tokio::task::spawn_blocking(move || {
            let size = original_size(&original.bytes)?;
            let mut rgba = vec![0; size.2];
            decode_original(&original.bytes, size, &mut rgba)?;
            Ok((size.0, size.1, rgba))
        })
        .await
        .map_err(|_| LoadError::transient("Could not decode image."))??
    } else {
        let thumbnail = read_attachment_preview(
            config,
            pin,
            identity,
            &at.session,
            &at.channel,
            attachment,
            DEADLINE,
        )
        .await
        .map_err(|error| LoadError::from_transport("Could not load thumbnail", error))?;
        let Some(thumbnail) = thumbnail else {
            return Ok(None);
        };
        let expected = thumbnail.width as usize * thumbnail.height as usize * 4;
        if expected == 0 || thumbnail.rgba.len() != expected {
            return Err(LoadError::permanent("Thumbnail data was invalid."));
        }
        (thumbnail.width, thumbnail.height, thumbnail.rgba)
    };
    Ok(Some(raster(width, height, rgba)))
}

/// An image for the shared store from tightly packed RGBA.
pub(crate) fn raster(width: u32, height: u32, rgba: Vec<u8>) -> Raster<Pixels> {
    Raster {
        bytes: rgba.len(),
        aspect: height as f32 / width as f32,
        image: Pixels::from_rgba(width, height, rgba),
    }
}

/// Where a verified download goes.
enum Destination {
    /// A file the user picked for it.
    Picked(FileHandle),
    /// The platform's downloads, under this display name.
    Platform(Arc<dyn AttachmentExport>, String),
}

/// Download an attachment to a private file, then hand it to its destination. Returns false if it
/// was cancelled before that.
async fn save(
    endpoint: &Endpoint,
    at: &ChannelRef,
    attachment: AttachmentId,
    destination: Destination,
    cancel: &Cancellation,
    cache: &Path,
) -> Result<bool> {
    static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);
    let transfer = match &destination {
        Destination::Platform(exports, name) => Some(ExportTransfer::start(
            NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed),
            name,
            exports.clone(),
        )),
        Destination::Picked(_) => None,
    };
    let observer = match (&destination, &transfer) {
        (Destination::Platform(exports, _), Some(transfer)) => {
            Some((exports.clone(), transfer.id()))
        }
        _ => None,
    };
    let staged = Staged::Copy(cache.join(format!("download-{}", new_post_key()?)));
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(staged.path())
        .context("staging the download")?;
    let download = download_attachment_with_progress(
        &endpoint.config,
        &endpoint.pin,
        &endpoint.identity,
        &at.session,
        &at.channel,
        attachment,
        file,
        TRANSFER_DEADLINE,
        MAX_ATTACHMENT_BYTES,
        move |copied, total| {
            if let Some((observer, transfer)) = &observer {
                observer.progress(*transfer, copied, total);
            }
        },
    );
    let attachment = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(false),
        attachment = download => attachment?,
    };
    let cancel = cancel.clone();
    blocking(move || hand_over(destination, transfer, attachment, &cancel)).await
}

/// Give a finished download to its destination, unless it was cancelled. What the destination
/// already has is always finished.
fn hand_over(
    destination: Destination,
    transfer: Option<ExportTransfer>,
    mut attachment: DownloadedAttachment,
    cancel: &Cancellation,
) -> Result<bool> {
    if cancel.is_cancelled() {
        return Ok(false);
    }
    match destination {
        Destination::Platform(exports, _) => {
            // The platform reads through its own handle, so the staged name may go.
            if let Some(transfer) = transfer {
                exports.save(transfer.id(), &attachment)?;
                transfer.hand_off();
            }
        }
        Destination::Picked(file) => {
            use std::io::Seek;
            attachment.file.rewind()?;
            let mut writer = file.writer().context("opening the destination")?;
            std::io::copy(&mut attachment.file, &mut writer).context("writing the file")?;
        }
    }
    Ok(true)
}

/// Report a command that needs a connected remote that is not connected.
fn not_connected(command: Command, sink: &Sink) {
    let fault = Fault::offline();
    match command {
        Command::ListSessions { remote, generation } => sink(Event::Sessions {
            remote,
            generation,
            result: Err(fault),
        }),
        Command::Summary {
            remote,
            generation,
            session,
        } => sink(Event::Summary {
            remote,
            generation,
            session_id: session.session_id,
            result: Err(fault),
        }),
        Command::OpenSession { generation, .. } => sink(Event::Catalog {
            generation,
            result: Err(fault),
        }),
        Command::ListManagedHarnesses { generation, .. } => sink(Event::ManagedHarnesses {
            generation,
            result: Err(fault),
        }),
        Command::Create { generation, .. } | Command::CreateAgent { generation, .. } => {
            sink(Event::Created {
                generation,
                outcome: CreationOutcome::Rejected(fault.message),
            })
        }
        Command::WatchUsage { generation, .. } => sink(Event::Usage {
            generation,
            result: Err(fault.message),
        }),
        Command::WatchPane { generation, .. } => sink(Event::PaneEnded(generation, Err(fault))),
        Command::ListChannels { generation, .. } => sink(Event::Channels(generation, Err(fault))),
        Command::FindChannel { generation, .. } => {
            sink(Event::ChannelFound(generation, Err(fault)))
        }
        Command::WatchChannel { generation, .. } => {
            sink(Event::ChannelEnded(generation, Err(fault)))
        }
        Command::History { generation, .. } => sink(Event::History(generation, Err(fault))),
        Command::ChannelMembers { request, .. } => sink(Event::ChannelMembers(request, None)),
        Command::Upload { at, request, .. } => sink(Event::Uploaded {
            at,
            request,
            result: Err(fault),
        }),
        Command::Post { at, request, .. } => sink(Event::Posted {
            remote: at.remote,
            request,
            outcome: PostOutcome::Rejected(fault.message),
        }),
        Command::ResolveQuestion { at, request, .. } => sink(Event::QuestionResolved {
            remote: at.remote,
            request,
            outcome: QuestionOutcome::Rejected(fault.message),
        }),
        Command::CheckQuestion { at, request, .. } => sink(Event::QuestionChecked {
            remote: at.remote,
            request,
            result: Err(fault),
        }),
        Command::Image { key, attempt, .. } => sink(Event::Image(
            key,
            attempt,
            Err(LoadError::transient(fault.message)),
        )),
        Command::Script { request, .. } => sink(Event::Script(request.run, Err(fault))),
        Command::Save { request, .. } => sink(Event::Saved(request, Err(fault))),
        Command::Decide { .. } => sink(Event::Decided(Err(fault.message))),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::{FILE, GlassPreference, RANGES, defaults};
    use crate::model::{Model, Occurrence};
    use bkpr_mobile_core::platform::AttachmentExportObserver;
    use std::cell::Cell;

    /// An empty private directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("bkpr-rune-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn files(&self) -> usize {
            std::fs::read_dir(&self.0).unwrap().count()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn block_on<T>(work: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, work)
    }

    /// The loopback `address` under a key that is not there.
    fn loopback(address: &str) -> Endpoint {
        let pin =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIP35c+SPQXKga360JbmcPLQ/6jHe1f/VQY8uLonOcxWz";
        let profile = HostProfile::new(address, "me", "", pin).unwrap();
        let (config, pin) = profile.endpoint().unwrap();
        Endpoint {
            config,
            pin,
            identity: UserIdentity::ed25519_file_pinned("/nonexistent".into(), String::new()),
        }
    }

    /// A connection to the loopback `address`, with a password or with a key.
    fn connection(address: &str, password: Option<&str>) -> Connection {
        let (built, endpoint) = oneshot::channel();
        let _ = built.send(Ok(loopback(address)));
        Connection {
            remote: "remote".into(),
            generation: 1,
            endpoint,
            password: password.map(Into::into),
            install: false,
            cancel: Cancellation::new(),
            discovered: Discovered::default(),
        }
    }

    /// Connect to a loopback server that hangs up on every connection. Returns the reports, how
    /// long each retry waited, and how often it connected.
    fn refused(password: Option<&str>) -> (Vec<String>, Vec<Duration>, usize) {
        let reports = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let log = reports.clone();
        let waiting = Mutex::new(None::<tokio::time::Instant>);
        // Tokio's clock is stopped exactly while a retry waits, so it jumps to the end of the wait.
        // It runs whenever a connection is open, or it could time one out before the socket answers.
        let sink: Sink = Arc::new(move |event| {
            let Event::Discovery { status, .. } = event else {
                panic!("not a discovery");
            };
            let (reports, waits) = &mut *log.lock().unwrap();
            let mut waiting = waiting.lock().unwrap();
            if let Some(since) = waiting.take() {
                waits.push(since.elapsed());
                tokio::time::resume();
            }
            reports.push(match status {
                Discovery::Connecting(status) => status,
                Discovery::Retrying(status) => {
                    tokio::time::pause();
                    *waiting = Some(tokio::time::Instant::now());
                    status.rsplit_once(" · ").expect("a wait").1.to_owned()
                }
                Discovery::Connected(_) => "connected".into(),
                Discovery::Failed(_) => "failed".into(),
            });
        });
        let connections = Rc::new(Cell::new(0));
        let counted = connections.clone();
        block_on(async {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let connection = connection(&server.local_addr().unwrap().to_string(), password);
            let discovered = connection.discovered.clone();
            // Goes with the `LocalSet`, also when an assertion fails.
            tokio::task::spawn_local(async move {
                while server.accept().await.is_ok() {
                    counted.set(counted.get() + 1);
                }
            });
            // Longer than all waits together, which count on this clock.
            let limit = Duration::from_secs(60);
            let connecting = tokio::time::timeout(limit, connect(connection, sink));
            connecting.await.expect("discovery ends");
            assert!(discovered.borrow().is_none());
        });
        let (reports, waits) = std::mem::take(&mut *reports.lock().unwrap());
        (reports, waits, connections.get())
    }

    #[test]
    fn a_failing_host_is_retried_five_times_with_growing_waits() {
        let (reports, waits, connections) = refused(None);
        assert_eq!(
            reports,
            [
                "Reading sessions…",
                "Retrying in 1s",
                "Retry 1 of 5…",
                "Retrying in 2s",
                "Retry 2 of 5…",
                "Retrying in 4s",
                "Retry 3 of 5…",
                "Retrying in 8s",
                "Retry 4 of 5…",
                "Retrying in 16s",
                "Retry 5 of 5…",
                "failed",
            ]
        );
        assert_eq!(waits.len(), 5);
        for (waited, expected) in waits.into_iter().zip([1, 2, 4, 8, 16]) {
            let expected = Duration::from_secs(expected);
            // The timer rounds up to a millisecond.
            let rounded = expected..expected + Duration::from_millis(5);
            assert!(rounded.contains(&waited), "{waited:?}");
        }
        assert_eq!(connections, 6);
    }

    /// A typed password is used once and never kept for another attempt.
    #[test]
    fn a_failing_password_visit_is_not_retried() {
        let (reports, waits, connections) = refused(Some("fixture"));
        assert_eq!(reports, ["Reading sessions…", "failed"]);
        assert_eq!((waits.len(), connections), (0, 1));
    }

    #[test]
    fn a_cancelled_connection_hangs_up_and_reports_nothing_more() {
        // A server that accepts the connection and never answers.
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap().to_string();
        let reports = Arc::new(AtomicU64::new(0));
        let count = reports.clone();
        let sink: Sink = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let connection = connection(&address, Some("fixture"));
        let (cancel, discovered) = (connection.cancel.clone(), connection.discovered.clone());
        let limit = Duration::from_secs(10);
        block_on(async {
            let task = tokio::task::spawn_local(connect(connection, sink));
            let mut client = blocking(move || Ok(server.accept()?.0)).await.unwrap();
            let before = reports.load(Ordering::SeqCst);
            cancel.cancel();
            tokio::time::timeout(limit, task).await.unwrap().unwrap();
            blocking(move || {
                client.set_read_timeout(Some(limit))?;
                Ok(client.read_to_end(&mut Vec::new())?)
            })
            .await
            .expect("the client hung up");
            assert_eq!(reports.load(Ordering::SeqCst), before);
        });
        assert!(discovered.borrow().is_none());
    }

    /// A device whose key can only be read once told to.
    struct SlowKey(Mutex<std::sync::mpsc::Receiver<()>>);

    impl Identities for SlowKey {
        fn load(&self) -> Result<Option<crate::identity::DeviceKey>> {
            Ok(None)
        }
        fn create(&self) -> Result<crate::identity::DeviceKey> {
            anyhow::bail!("no key")
        }
        fn can_create(&self) -> bool {
            false
        }
        fn identity(&self, _: &str) -> Result<UserIdentity> {
            let _ = self.0.lock().unwrap().recv();
            anyhow::bail!("no key")
        }
        fn forget(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_slow_key_read_delays_only_setup_work_and_loses_none() {
        let (answer, waiting) = std::sync::mpsc::channel();
        let services = Services::new(Arc::new(SlowKey(Mutex::new(waiting))), PathBuf::new());
        let (events, mut received) = mpsc::unbounded_channel();
        let sink: Sink = Arc::new(move |event| {
            let _ = events.send(match event {
                Event::InputRefused(7, ..) => "input",
                Event::Discovery { .. } => "discovery",
                Event::Stored { .. } => "stored",
                Event::Hosts { .. } => "hosts",
                _ => "other",
            });
        });
        let pin =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIP35c+SPQXKga360JbmcPLQ/6jHe1f/VQY8uLonOcxWz";
        let profile = HostProfile::new("tower.example.org", "me", "", pin).unwrap();
        let (commands, queue) = mpsc::unbounded_channel();
        for command in [
            Command::Connect {
                generation: 1,
                host: Box::new(hosts::HostEntry::fixed(profile.clone())),
                fingerprint: String::new(),
                password: None,
                install: false,
                cancel: Cancellation::new(),
            },
            Command::Store {
                generation: 2,
                change: Change::Add(profile),
            },
            Command::PaneInput {
                generation: 7,
                input: bkpr_foreground_transport::PaneInput::Disable,
                submit: None,
            },
        ] {
            assert!(commands.send(command).is_ok());
        }
        let mut seen = block_on(async {
            let worker = tokio::task::spawn_local(run(Arc::new(services), sink, queue));
            let first = tokio::time::timeout(Duration::from_secs(10), received.recv()).await;
            assert_eq!(first.expect("the key read blocks input"), Some("input"));
            assert!(received.try_recv().is_err());
            // Leaving the app still finishes the save.
            drop(commands);
            answer.send(()).unwrap();
            worker.await.unwrap();
            let mut seen = Vec::new();
            while let Ok(event) = received.try_recv() {
                seen.push(event);
            }
            seen
        });
        seen.retain(|event| *event != "discovery");
        assert_eq!(seen, ["stored", "hosts"]);
    }

    /// Ask for all of `choices` to be saved at `path` at once. Returns the reports of a worker that
    /// has finished every save.
    fn saved(path: &Path, choices: &[GlassPreference]) -> Vec<Result<(), String>> {
        let services = Services {
            appearance: Some(path.into()),
            ..Services::new(
                Arc::new(crate::identity::FileIdentity("/nonexistent".into())),
                PathBuf::new(),
            )
        };
        let (report, mut reports) = mpsc::unbounded_channel();
        let sink: Sink = Arc::new(move |event| {
            let Event::AppearanceSaved(result) = event else {
                panic!("not a save");
            };
            report.send(result).unwrap();
        });
        let (commands, queue) = mpsc::unbounded_channel();
        for choice in choices {
            assert!(commands.send(Command::SaveAppearance(*choice)).is_ok());
        }
        drop(commands);
        block_on(async {
            run(Arc::new(services), sink, queue).await;
            // Each save holds the sink until it ends, reported or not.
            let mut seen = Vec::new();
            while let Some(result) = reports.recv().await {
                seen.push(result);
            }
            seen
        })
    }

    #[test]
    fn only_the_latest_appearance_is_saved_and_reported() {
        let scratch = Scratch::new("appearance");
        let folder = scratch.0.join("settings");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join(FILE);
        let [first, second, third] =
            [2.0, 8.0, 16.0].map(|blur| GlassPreference { blur, ..defaults() });
        let mut model = Model::new();
        let mut save = |choices: &[GlassPreference]| {
            let reports = saved(&path, choices);
            assert_eq!(reports.len(), 1, "one report, of the latest: {reports:?}");
            for report in reports {
                model.apply(Event::AppearanceSaved(report));
            }
            model.appearance_status.clone()
        };

        assert_eq!(save(&[first, second]), "");
        assert_eq!(GlassPreference::load(&path, &RANGES), second);

        // A file in place of the folder fails every save. The one replaced by a newer choice has
        // nothing to say, or it would clear the failure.
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "not a folder").unwrap();
        let status = save(&[first, third]);
        assert!(
            status.starts_with("Could not save appearance: "),
            "{status}"
        );

        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(save(&[third]), "");
        assert_eq!(GlassPreference::load(&path, &RANGES), third);
    }

    #[test]
    fn an_endless_file_is_refused_at_the_limit() {
        let mut staged = Vec::new();
        let limit = 100_000;
        let cancel = Cancellation::new();
        assert!(copy_bounded(&mut std::io::repeat(0), &mut staged, limit, &cancel).is_err());
        assert!(staged.len() as u64 <= limit);
        let mut exact = std::io::repeat(0).take(limit);
        copy_bounded(&mut exact, &mut std::io::sink(), limit, &cancel).unwrap();
    }

    /// Reads zeros forever, cancelling on its second read.
    struct Cancelling(Cancellation, u32);

    impl Read for Cancelling {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.1 += 1;
            if self.1 == 2 {
                self.0.cancel();
            }
            Ok(buffer.len())
        }
    }

    #[test]
    fn a_cancelled_copy_stops_reading() {
        let cancel = Cancellation::new();
        let mut reader = Cancelling(cancel.clone(), 0);
        let copied = copy_bounded(&mut reader, &mut std::io::sink(), u64::MAX, &cancel);
        assert!(copied.is_err());
        assert_eq!(reader.1, 2);
    }

    #[test]
    fn a_staged_upload_never_outlives_its_use() {
        let scratch = Scratch::new("staging");
        let source = || UploadSource::File(FileHandle::from_bytes("a.txt", *b"content"));
        let (cancel, staging) = (Cancellation::new(), Arc::default());
        let copy = || block_on(Staged::copy_of(source(), &scratch.0, &cancel, &staging));
        let staged = copy().unwrap();
        assert_eq!(std::fs::read(staged.path()).unwrap(), b"content");
        drop(staged);
        assert_eq!(scratch.files(), 0);
        cancel.cancel();
        assert!(copy().is_err());
        assert_eq!(scratch.files(), 0);
    }

    /// A document whose provider answers only once its sender is dropped, counting its readers.
    struct Stuck(Mutex<Option<std::sync::mpsc::Receiver<()>>>, Arc<AtomicU64>);

    impl rune::FileHandleProvider for Stuck {
        fn reader(&self) -> std::io::Result<Box<dyn Read + Send>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            if let Some(answer) = self.0.lock().unwrap().take() {
                let _ = answer.recv();
            }
            Ok(Box::new(std::io::empty()))
        }
    }

    #[test]
    fn a_stuck_provider_holds_one_copy_however_often_it_is_retried() {
        let scratch = Scratch::new("stuck");
        let staging = Arc::default();
        let readers = Arc::new(AtomicU64::new(0));
        let (answer, waiting) = std::sync::mpsc::channel::<()>();
        let provider = Stuck(Mutex::new(Some(waiting)), readers.clone());
        let file = FileHandle::from_provider("a.txt", provider);
        block_on(async {
            let cancel = Cancellation::new();
            let copy = Staged::copy_of(
                UploadSource::File(file.clone()),
                &scratch.0,
                &cancel,
                &staging,
            );
            let stop = async {
                while readers.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
                cancel.cancel();
            };
            let (stopped, ()) = tokio::join!(copy, stop);
            assert!(stopped.is_err());
            let retry = async || {
                Staged::copy_of(
                    UploadSource::File(file.clone()),
                    &scratch.0,
                    &Cancellation::new(),
                    &staging,
                )
                .await
            };
            for _ in 0..3 {
                let refused = retry().await.err().expect("refused");
                assert_eq!(refused.to_string(), STAGING_BUSY);
            }
            assert_eq!(readers.load(Ordering::SeqCst), 1);
            drop(answer);
            while staging.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            assert!(retry().await.is_ok());
        });
        assert_eq!(scratch.files(), 0);
    }

    /// A device that logs its picks and can refuse to open a picker.
    struct Picker(bool, Mutex<Vec<String>>);

    impl Device for Picker {
        fn configure_downloads(&self, _: bool) {}
        fn open_distributor_listing(&self) {}
        fn pick_attachment(&self, request: i64) -> Result<()> {
            ensure!(self.0, "no picker");
            self.1.lock().unwrap().push(format!("pick {request}"));
            Ok(())
        }
        fn cancel_attachment_pick(&self, request: i64) {
            self.1.lock().unwrap().push(format!("cancel {request}"));
        }
        fn paper_bars(&self, _: BarFrame, _: bool) {}
    }

    #[test]
    fn a_pick_ends_with_what_waits_for_it() {
        for (opens, log, failures) in [(true, &["pick 7", "cancel 7"][..], 0), (false, &[], 1)] {
            let device = Arc::new(Picker(opens, Mutex::default()));
            let services = Services {
                device: Some(device.clone()),
                ..Services::new(
                    Arc::new(crate::identity::FileIdentity("/nonexistent".into())),
                    PathBuf::new(),
                )
            };
            let failed = Arc::new(AtomicU64::new(0));
            let count = failed.clone();
            let sink: Sink = Arc::new(move |event| {
                if matches!(
                    event,
                    Event::AttachmentPicked {
                        request: 7,
                        file: Err(_)
                    }
                ) {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            });
            let cancel = Cancellation::new();
            let (commands, queue) = mpsc::unbounded_channel();
            let pick = Command::PickAttachment {
                request: 7,
                cancel: cancel.clone(),
            };
            assert!(commands.send(pick).is_ok());
            // Losing the foreground to the picker itself doesn't end the pick.
            assert!(commands.send(Command::StopAll).is_ok());
            drop(commands);
            block_on(async {
                run(Arc::new(services), sink, queue).await;
                tokio::task::yield_now().await;
                assert_eq!(device.1.lock().unwrap().len(), usize::from(opens));
                cancel.cancel();
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            assert_eq!(*device.1.lock().unwrap(), log);
            assert_eq!(failed.load(Ordering::SeqCst), failures);
        }
    }

    /// Downloads of a platform that loses the foreground while it accepts one.
    struct Export(Cancellation, Mutex<Vec<&'static str>>);

    impl AttachmentExportObserver for Export {
        fn started(&self, _: u64, _: &str) {}
        fn progress(&self, _: u64, _: u64, _: u64) {}
        fn ended(&self, _: u64) {
            self.1.lock().unwrap().push("ended");
        }
    }

    impl AttachmentExport for Export {
        fn save(&self, _: u64, _: &DownloadedAttachment) -> Result<()> {
            self.0.cancel();
            self.1.lock().unwrap().push("saved");
            Ok(())
        }
    }

    /// A finished download of some file.
    fn downloaded() -> DownloadedAttachment {
        DownloadedAttachment {
            file: std::fs::File::open(std::env::current_exe().unwrap()).unwrap(),
            name: "a.txt".into(),
            mime_type: "text/plain".into(),
        }
    }

    #[test]
    fn a_save_with_nowhere_to_go_fails() {
        let scratch = Scratch::new("save-nowhere");
        let (_, key) = std::sync::mpsc::channel();
        let identities = Arc::new(SlowKey(Mutex::new(key)));
        let services = Arc::new(Services::new(identities, scratch.0.clone()));
        let mut state = State::default();
        let endpoint = Discovered::default();
        endpoint.replace(Some(Arc::new(loopback("127.0.0.1:1"))));
        let cancel = Cancellation::new();
        state
            .remotes
            .insert("remote".into(), Slot { cancel, endpoint });
        let events = Arc::new(Mutex::new(Vec::new()));
        let reported = events.clone();
        let sink: Sink = Arc::new(move |event| reported.lock().unwrap().push(event));
        let request = Occurrence::fresh();
        let save = Command::Save {
            request,
            at: ChannelRef {
                remote: "remote".into(),
                session: crate::fixtures::catalog().session,
                channel: crate::fixtures::channels().remove(0),
            },
            key: Key::full("message", "attachment"),
            name: "a.txt".into(),
            destination: None,
            cancel: Cancellation::new(),
        };
        connected(save, &mut state, sink, &services);
        let events = events.lock().unwrap();
        let [Event::Saved(saved, Err(fault))] = events.as_slice() else {
            panic!("{} reports, or no failure", events.len());
        };
        assert_eq!(*saved, request);
        assert_eq!(
            fault.message,
            "Saving files is not available on this device."
        );

        // The folder of a picked file can also be gone by the time its download ends.
        let picked = scratch.0.join("gone").join("a.txt");
        let destination = Destination::Picked(FileHandle::from_path(&picked));
        let error = hand_over(destination, None, downloaded(), &Cancellation::new()).unwrap_err();
        assert!(describe(&error).contains("opening the destination"));
        assert!(!picked.exists());
        assert_eq!(scratch.files(), 0);
    }

    #[test]
    fn cancelling_stops_a_download_only_before_its_handoff() {
        for (cancelled, handed_over, log) in [(true, false, "ended"), (false, true, "saved")] {
            let cancel = Cancellation::new();
            if cancelled {
                cancel.cancel();
            }
            let export = Arc::new(Export(cancel.clone(), Mutex::default()));
            let transfer = ExportTransfer::start(1, "a.txt", export.clone());
            let destination = Destination::Platform(export.clone(), "a.txt".into());
            let result = hand_over(destination, Some(transfer), downloaded(), &cancel).unwrap();
            assert_eq!(result, handed_over);
            assert_eq!(*export.1.lock().unwrap(), [log]);
        }
    }
}
