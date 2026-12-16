//! Native pane ownership, terminal state and independent client projections for Bkpr.
#![deny(missing_docs)]

pub mod authority;
pub mod channels;
pub mod daemon;
pub mod diagnostics;
pub mod notifications;
#[cfg(target_os = "linux")]
mod process_tree;
use bkpr_protocol::scene_wire;
mod control_lease;
pub(crate) use control_lease::ControlLease;
mod environment;
mod harness;
mod harness_process;
#[cfg(target_os = "linux")]
mod managed_x11;
#[cfg(target_os = "linux")]
pub use managed_x11::run_managed_x11_supervisor;
pub mod registry;
mod search;
mod selection;
mod ssh_agent;
pub mod transport;
mod writer;

use anyhow::{Context, Result, bail, ensure};
use authority::Authority;
#[cfg(test)]
use bkpr_protocol::ViewSpec;
use bkpr_protocol::{
    ClipboardContent, ClipboardLocation, ClipboardPending, ClipboardResponse, Effect, Event, Frame,
    KeyEvent, MouseEvent, PaneCapabilities, PaneColorOverrides, PanePayload, PaneSnapshot, Payload,
    ProgramStatus, SelectionEvent, SelectionSnapshot, Size, SizeOwner,
};
use bkpr_protocol::{MAX_INPUT_BYTES, PaneRequest as Request, valid_size};
use bkpr_protocol::{MAX_SEARCH_BYTES, SearchAction, SearchSnapshot};
use bkpr_terminal_engine::Terminal;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);

struct ClipboardWait {
    info: ClipboardPending,
    response: mpsc::SyncSender<ClipboardResponse>,
}
struct PasteOrigin {
    view_id: String,
    expires: Instant,
}
#[derive(Default)]
struct PasteGrants {
    next: u64,
    origins: BTreeMap<u64, PasteOrigin>,
    revoked: Vec<u64>,
}
struct Published {
    frame: Option<Arc<Frame>>,
    revision: u64,
    // Canonical scene identity, independent of attachment/search/status publication.
    scene_revision: u64,
    events: VecDeque<Event>,
    event_sequence: u64,
    scroll_frames: BTreeMap<String, Arc<Frame>>,
    selections: BTreeMap<String, (u64, SelectionSnapshot)>,
    searches: BTreeMap<String, (u64, SearchSnapshot)>,
    status: Vec<ProgramStatus>,
    status_changed_at_ms: BTreeMap<String, u64>,
    title: Option<String>,
    color_overrides: PaneColorOverrides,
    title_changed: bool,
    recovery_title: registry::recovery::TitleCapture,
    program_identity: Option<bkpr_protocol::ProcessIdentity>,
    lifecycle: String,
    exit_code: Option<u32>,
    error: Option<String>,
    pid: Option<u32>,
}
impl Default for Published {
    fn default() -> Self {
        Self {
            frame: None,
            scroll_frames: BTreeMap::new(),
            selections: BTreeMap::new(),
            searches: BTreeMap::new(),
            status: Vec::new(),
            status_changed_at_ms: BTreeMap::new(),
            title: None,
            color_overrides: PaneColorOverrides::default(),
            title_changed: false,
            recovery_title: Default::default(),
            program_identity: None,
            revision: 0,
            scene_revision: 0,
            events: VecDeque::new(),
            event_sequence: 0,
            lifecycle: "starting".into(),
            exit_code: None,
            error: None,
            pid: None,
        }
    }
}
impl Published {
    fn set_frame(&mut self, frame: Arc<Frame>) -> Result<()> {
        if self
            .frame
            .as_ref()
            .is_none_or(|previous| !same_scene(previous, &frame))
        {
            self.scene_revision = self
                .scene_revision
                .checked_add(1)
                .context("terminal scene revision exhausted")?;
        }
        self.frame = Some(frame);
        Ok(())
    }
    fn set_status(&mut self, status: Vec<ProgramStatus>) -> bool {
        if self.status == status {
            return false;
        }
        let observed_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        self.status_changed_at_ms
            .retain(|id, _| status.iter().any(|record| &record.id == id));
        for record in &status {
            if !self.status.iter().any(|previous| previous == record) {
                self.status_changed_at_ms
                    .insert(record.id.clone(), observed_at_ms);
            }
        }
        self.status = status;
        true
    }
}
/// Snapshot extraction already owns the cells. Compare them without another copy
/// or serialization; immutable image generations identify pixels without scanning
/// potentially large pixel buffers on attachment-only publications.
fn same_scene(previous: &Frame, current: &Frame) -> bool {
    previous.size == current.size
        && previous.cursor == current.cursor
        && previous.foreground == current.foreground
        && previous.background == current.background
        && previous.palette == current.palette
        && previous.alternate_screen == current.alternate_screen
        && previous.mouse_reporting == current.mouse_reporting
        && previous.scrollback_total == current.scrollback_total
        && previous.scrollback_offset == current.scrollback_offset
        && previous.placements == current.placements
        && previous.images.len() == current.images.len()
        && previous
            .images
            .iter()
            .zip(&current.images)
            .all(|(previous, current)| {
                previous.id == current.id
                    && previous.generation == current.generation
                    && previous.width == current.width
                    && previous.height == current.height
                    && previous.format == current.format
            })
        && previous.rows == current.rows
}
struct ColorUpdate {
    view_id: String,
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    cursor: Option<[u8; 3]>,
    palette: Option<Box<[[u8; 3]; 256]>>,
    ansi: Option<[[u8; 3]; 16]>,
    observed_ansi: Option<[[u8; 3]; 16]>,
}
#[derive(Default)]
struct AppliedColors {
    owner: String,
    observed: Option<Box<[[u8; 3]; 256]>>,
    observed_ansi: Option<[[u8; 3]; 16]>,
    applied_ansi: Option<[[u8; 3]; 16]>,
}
impl AppliedColors {
    fn target_palette(&self, update: &ColorUpdate) -> Option<[[u8; 3]; 256]> {
        let same_owner = self.owner == update.view_id;
        let factory = Terminal::factory_palette();
        let cached_full = self.observed.as_deref().filter(|_| same_owner);
        let cached_ansi = self
            .observed_ansi
            .as_ref()
            .filter(|_| same_owner && update.palette.is_none());
        let full = update.palette.as_deref().or(cached_full).unwrap_or(factory);
        let ansi = update
            .ansi
            .as_ref()
            .or(update.observed_ansi.as_ref())
            .or(cached_ansi)
            .map_or(&full[..16], |ansi| ansi.as_slice());
        let previous = self.observed.as_deref().unwrap_or(factory);
        let previous_ansi = self
            .applied_ansi
            .as_ref()
            .map_or(&factory[..16], |ansi| ansi.as_slice());
        if previous_ansi == ansi
            && ((same_owner && update.palette.is_none()) || previous[16..] == full[16..])
        {
            return None;
        }
        let mut palette = *full;
        palette[..16].copy_from_slice(ansi);
        Some(palette)
    }
    fn apply<'w>(
        &mut self,
        terminal: &mut Terminal,
        writer: &'w writer::Queue,
        update: ColorUpdate,
        palette: Option<&[[u8; 3]; 256]>,
    ) -> Result<(bool, Option<writer::Reservation<'w>>)> {
        let (changed, report) = terminal.set_theme_colors(
            update.foreground,
            update.background,
            update.cursor,
            palette,
            |report| writer.reserve_internal(report),
        )?;
        let same_owner = self.owner == update.view_id;
        if !same_owner || update.palette.is_some() || update.observed_ansi.is_some() {
            self.observed_ansi = update.observed_ansi;
        }
        if !same_owner || update.palette.is_some() {
            self.observed = update.palette;
        }
        if !same_owner {
            self.owner = update.view_id;
        }
        if let Some(palette) = palette {
            self.applied_ansi = palette.first_chunk::<16>().copied();
        }
        Ok((changed, report))
    }
}
enum Mutation {
    Colors(ColorUpdate),
    Raw(String, Vec<u8>),
    Paste(String, Vec<u8>),
    PasteContents(String, Vec<ClipboardContent>, ClipboardLocation, bool),
    Key(String, KeyEvent, Option<u64>),
    Mouse(String, MouseEvent, Option<u64>),
    Focus(String, Option<u64>),
    Scroll {
        view_id: String,
        delta: i64,
    },
    Select {
        view_id: String,
        inspection_epoch: u64,
        event: SelectionEvent,
    },
    CopySelection {
        view_id: String,
        inspection_epoch: u64,
    },
    Search {
        view_id: String,
        inspection_epoch: u64,
        action: SearchAction,
    },
    Terminate,
    Shutdown,
}
fn release_cleanup(mutation: &Mutation) -> bool {
    matches!(
        mutation,
        Mutation::Key(
            _,
            KeyEvent {
                action: bkpr_protocol::KeyAction::Release,
                ..
            },
            _
        ) | Mutation::Mouse(
            _,
            MouseEvent {
                action: bkpr_protocol::MouseAction::Release,
                ..
            },
            _
        ) | Mutation::Focus(_, None)
    )
}
enum CommandOutcome {
    Applied(Option<u64>),
    Completed,
    Copied(Option<Vec<u8>>),
    Searched(Option<u64>),
}
impl CommandOutcome {
    fn response(self) -> Value {
        match self {
            Self::Searched(generation) => json!({"accepted":true,"generation":generation}),
            Self::Applied(id) => {
                json!({"accepted":true,"write_id":id,"semantics":"queued_once_no_replay"})
            }
            Self::Completed => {
                json!({"accepted":false,"write_id":null,"semantics":"execution_completed"})
            }
            Self::Copied(bytes) => match bytes {
                Some(data) => json!({"copied":true,"contents":[{"mime":"text/plain","data":data}]}),
                None => json!({"copied":false,"contents":[]}),
            },
        }
    }
}
type CommandResult = std::result::Result<CommandOutcome, String>;
struct Command {
    mutation: Mutation,
    client: Option<Arc<registry::sessions::ClientLease>>,
    control: Option<ControlLease>,
    result: mpsc::SyncSender<CommandResult>,
}
fn completed_command(published: &Published, mutation: &Mutation) -> CommandResult {
    if published.lifecycle == "fault" {
        return Err(published
            .error
            .clone()
            .unwrap_or_else(|| "pane execution faulted".into()));
    }
    if matches!(
        published.lifecycle.as_str(),
        "draining" | "exited" | "terminated"
    ) {
        if matches!(mutation, Mutation::Shutdown | Mutation::Focus(..))
            || matches!(mutation, Mutation::Mouse(_, event, _)
                if event.action == bkpr_protocol::MouseAction::Release)
            || matches!(mutation, Mutation::Key(_, event, _)
                if event.action == bkpr_protocol::KeyAction::Release)
        {
            return Ok(CommandOutcome::Completed);
        }
        if matches!(mutation, Mutation::Terminate) {
            return Err("pane execution completed before explicit termination was accepted".into());
        }
        return Err("pane execution has completed; input was not accepted".into());
    }
    Err("pane worker stopped without a completed execution".into())
}
#[derive(Default)]
struct SnapshotChanges {
    revision: Mutex<u64>,
    wake: Condvar,
}
impl SnapshotChanges {
    fn revision(&self) -> u64 {
        *self.revision.lock().unwrap()
    }
    fn notify(&self) {
        let mut revision = self.revision.lock().unwrap();
        *revision = revision.wrapping_add(1);
        self.wake.notify_all();
    }
    fn wait(&self, after: u64, wait_ms: u64) {
        if wait_ms == 0 {
            return;
        }
        let revision = self.revision.lock().unwrap();
        let _ = self
            .wake
            .wait_timeout_while(
                revision,
                Duration::from_millis(wait_ms.min(1000)),
                |revision| *revision == after,
            )
            .unwrap();
    }
}
#[cfg(test)]
struct ResizeBarrier {
    entered: mpsc::SyncSender<Size>,
    resume: Mutex<mpsc::Receiver<()>>,
}
#[cfg(all(test, target_os = "linux"))]
struct SnapshotBarrier {
    entered: mpsc::SyncSender<()>,
    resume: mpsc::Receiver<()>,
}
type BeforeTerminate = Arc<dyn Fn() -> Result<()> + Send + Sync>;
type StatusObserver = Box<dyn Fn(bkpr_terminal_engine::ProgramStatusView<'_>, bool) + Send + Sync>;
type RecoveryTitleObserver = Box<dyn Fn(&Shared, &str, u64, libc::pid_t) + Send + Sync>;
struct Shared {
    authority: Mutex<Authority>,
    published: Mutex<Published>,
    clipboard: Mutex<Option<ClipboardWait>>,
    // Retain wait/tree ownership after a worker fault so close can retry cleanup.
    cleanup: Mutex<Option<OwnedChild>>,
    // Preserve native/input command FIFO without blocking view-policy acceptance.
    requests: Mutex<()>,
    // Submission and final queue retirement are atomic; never hold while awaiting a reply.
    command_gate: Mutex<()>,
    view_policy: Mutex<()>,
    pane_id: String,
    writer: Mutex<Option<Arc<writer::Queue>>>,
    paste: Mutex<PasteGrants>,
    changes: Arc<SnapshotChanges>,
    delta_frames: Mutex<BTreeMap<String, (u64, Arc<Frame>)>>,
    selection_revoked: Mutex<std::collections::BTreeSet<String>>,
    finished: AtomicBool,
    forgotten: AtomicBool,
    on_finish: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    before_terminate: Mutex<Option<BeforeTerminate>>,
    resize_wake: crossbeam_channel::Sender<()>,
    root: Mutex<Option<harness_process::Process>>,
    spawn_environment: Option<harness::SpawnEnvironment>,
    session: Option<(String, String)>,
    workspace: Option<(String, String)>,
    ssh_agent_socket: Option<PathBuf>,
    status_reset: AtomicBool,
    status_epoch: std::sync::atomic::AtomicU64,
    status_feed_epoch: std::sync::atomic::AtomicU64,
    status_dirty: AtomicBool,
    status_wake: Option<crossbeam_channel::Sender<()>>,
    status_observer: std::sync::OnceLock<StatusObserver>,
    recovery_title_observer: std::sync::OnceLock<RecoveryTitleObserver>,
    notification_capture: Mutex<registry::notification_capture::Capture>,
    #[cfg(test)]
    resize_barrier: Mutex<Option<Arc<ResizeBarrier>>>,
    #[cfg(all(test, target_os = "linux"))]
    snapshot_barrier: Mutex<Option<SnapshotBarrier>>,
    #[cfg(all(test, target_os = "linux"))]
    control_request_wait: Mutex<Option<mpsc::SyncSender<()>>>,
}
impl Shared {
    fn has_recovery_title_source(&self) -> bool {
        self.published.lock().unwrap().recovery_title.has_source()
    }

    fn notify_status_changed(&self) {
        self.status_dirty.store(true, Ordering::Release);
        if let Some(wake) = &self.status_wake {
            let _ = wake.try_send(());
        }
    }
}
/// Cloneable handle to one backend-owned PTY execution and its independent views.
#[derive(Clone)]
pub struct Pane {
    shared: Arc<Shared>,
    commands: crossbeam_channel::Sender<Command>,
}
/// Explicit process launch configuration for a pane.
pub struct SpawnSpec {
    /// Executable followed by arguments; no shell is inserted.
    pub argv: Vec<String>,
    /// Absolute HOME, created for an isolated environment or otherwise required to exist.
    pub home: PathBuf,
    /// Initial terminal grid and cell-pixel dimensions.
    pub size: Size,
    /// Whether a dedicated owner may manage all adopted children; false in shared-process tests.
    pub isolated_process: bool,
    /// Existing absolute working directory.
    pub cwd: PathBuf,
    /// Whether to construct a private environment instead of inheriting ambient values.
    pub isolated_environment: bool,
}
struct PreparedSpawnSpec(SpawnSpec);
impl PreparedSpawnSpec {
    fn new(spec: SpawnSpec) -> Result<Self> {
        valid_size(spec.size)?;
        if spec.argv.is_empty() {
            bail!("empty shell argv");
        }
        if spec.isolated_environment {
            prepare_home(&spec.home)?;
        } else if !spec.home.is_absolute() || !spec.home.is_dir() {
            bail!("HOME must be an existing absolute directory");
        }
        if !spec.cwd.is_absolute() || !spec.cwd.is_dir() {
            bail!("cwd must be an existing absolute directory");
        }
        Ok(Self(spec))
    }
}
struct SpawnContext {
    session: (String, String),
    workspace: Option<(String, String)>,
}
impl Pane {
    /// Start a PTY execution and wait for worker readiness.
    /// Rejects invalid argv, geometry or directories, and reports PTY/worker startup failures.
    pub fn spawn(spec: SpawnSpec) -> Result<Self> {
        Self::spawn_with_id(
            PreparedSpawnSpec::new(spec)?,
            Uuid::new_v4().to_string(),
            None,
            None,
            None,
            None,
        )
    }
    fn spawn_with_id(
        spec: PreparedSpawnSpec,
        pane_id: String,
        spawn_environment: Option<harness::SpawnEnvironment>,
        status_wake: Option<crossbeam_channel::Sender<()>>,
        context: Option<SpawnContext>,
        ssh_agent_socket: Option<PathBuf>,
    ) -> Result<Self> {
        let spec = spec.0;
        #[cfg(target_os = "linux")]
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let (session, workspace) = match context {
            Some(context) => (Some(context.session), context.workspace),
            None => (None, None),
        };
        let (resize_wake, resize_events) = crossbeam_channel::bounded(1);
        let shared = Arc::new(Shared {
            authority: Mutex::new(Authority::default()),
            published: Mutex::new(Published::default()),
            clipboard: Mutex::new(None),
            cleanup: Mutex::new(None),
            requests: Mutex::new(()),
            command_gate: Mutex::new(()),
            view_policy: Mutex::new(()),
            pane_id,
            writer: Mutex::new(None),
            paste: Mutex::new(PasteGrants::default()),
            changes: Arc::new(SnapshotChanges::default()),
            delta_frames: Mutex::new(BTreeMap::new()),
            selection_revoked: Mutex::new(Default::default()),
            finished: AtomicBool::new(false),
            forgotten: AtomicBool::new(false),
            on_finish: Mutex::new(None),
            before_terminate: Mutex::new(None),
            resize_wake,
            root: Mutex::new(None),
            spawn_environment,
            session,
            workspace,
            ssh_agent_socket,
            status_reset: AtomicBool::new(false),
            status_epoch: std::sync::atomic::AtomicU64::new(0),
            status_feed_epoch: std::sync::atomic::AtomicU64::new(0),
            status_dirty: AtomicBool::new(false),
            status_wake,
            status_observer: std::sync::OnceLock::new(),
            recovery_title_observer: std::sync::OnceLock::new(),
            notification_capture: Mutex::new(Default::default()),
            #[cfg(test)]
            resize_barrier: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            snapshot_barrier: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            control_request_wait: Mutex::new(None),
        });
        let (commands, rx) = crossbeam_channel::bounded(64);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let state = shared.clone();
        thread::Builder::new()
            .name("bkpr-pane".into())
            .spawn(move || {
                let mut termination_reply = None;
                let result = run_pane(
                    spec,
                    state.clone(),
                    &rx,
                    resize_events,
                    ready_tx,
                    &mut termination_reply,
                );
                diagnostics::record(
                    if result.is_ok() {
                        "pane.exit"
                    } else {
                        "pane.fault"
                    },
                    Some(&state.pane_id),
                    if result.is_ok() {
                        "completed"
                    } else {
                        "failed"
                    },
                );
                let _gate = state.command_gate.lock().unwrap();
                let mut published = state.published.lock().unwrap();
                published.selections.clear();
                published.searches.clear();
                if let Err(error) = &result {
                    published.lifecycle = "fault".into();
                    published.error = Some(format!("{error:#}"));
                } else if termination_reply.is_some() {
                    published.lifecycle = "terminated".into();
                }
                state.finished.store(true, Ordering::Release);
                if let Some(reply) = termination_reply {
                    let _ = reply.send(
                        result
                            .map(|()| CommandOutcome::Applied(None))
                            .map_err(|error| format!("{error:#}")),
                    );
                }
                for command in rx.try_iter() {
                    let _ = command
                        .result
                        .send(completed_command(&published, &command.mutation));
                }
                drop(published);
                drop(_gate);
                state.changes.notify();
                let notify = state.on_finish.lock().unwrap().clone();
                if let Some(notify) = notify {
                    notify();
                }
            })?;
        ready_rx
            .recv()
            .context("pane worker stopped during spawn")?
            .map_err(anyhow::Error::msg)?;
        diagnostics::record("pane.spawn", Some(&shared.pane_id), "started");
        Ok(Self { shared, commands })
    }
    #[cfg(test)]
    fn command(&self, mutation: Mutation) -> Result<CommandOutcome> {
        self.command_for_client(mutation, None)
    }
    #[cfg(test)]
    fn command_for_client(
        &self,
        mutation: Mutation,
        client: Option<Arc<registry::sessions::ClientLease>>,
    ) -> Result<CommandOutcome> {
        self.command_authorized(mutation, client, None)
    }
    fn command_authorized(
        &self,
        mutation: Mutation,
        client: Option<Arc<registry::sessions::ClientLease>>,
        control: Option<ControlLease>,
    ) -> Result<CommandOutcome> {
        if let Some(control) = &control {
            control.ensure_active()?;
        }
        if let Some(client) = &client {
            client.ensure_active()?;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let _gate = self.shared.command_gate.lock().unwrap();
            let published = self.shared.published.lock().unwrap();
            if self.shared.finished.load(Ordering::Acquire)
                && matches!(&mutation, Mutation::Terminate | Mutation::Shutdown)
            {
                drop(published);
                drop(_gate);
                return self.retry_cleanup(matches!(mutation, Mutation::Terminate));
            }
            if self.shared.finished.load(Ordering::Acquire)
                || (published.lifecycle != "running"
                    && !matches!(&mutation, Mutation::Terminate | Mutation::Shutdown))
            {
                return completed_command(&published, &mutation).map_err(anyhow::Error::msg);
            }
            drop(published);
            self.commands
                .try_send(Command {
                    mutation,
                    client,
                    control,
                    result: tx,
                })
                .map_err(|_| anyhow::anyhow!("pane command queue full or closed"))?;
        }
        rx.recv_timeout(Duration::from_secs(8))
            .context("pane command timed out; outcome unknown, do not retry input")?
            .map_err(anyhow::Error::msg)
    }
    fn terminate_unattached(&self) -> Result<()> {
        ensure!(
            !self.shared.forgotten.load(Ordering::Acquire),
            "pane was forgotten"
        );
        self.prepare_termination();
        let _serial = self.shared.requests.lock().unwrap();
        ensure!(
            !self.shared.forgotten.load(Ordering::Acquire),
            "pane was forgotten"
        );
        self.cancel_clipboard(None);
        self.command_authorized(Mutation::Terminate, None, None)?;
        Ok(())
    }

    fn prepare_termination(&self) {
        revoke_paste(&self.shared, None);
        self.cancel_clipboard(None);
    }

    fn retry_cleanup(&self, explicit: bool) -> Result<CommandOutcome> {
        if explicit {
            let before_terminate = self.shared.before_terminate.lock().unwrap().clone();
            if let Some(before_terminate) = before_terminate {
                before_terminate()?;
            }
        }
        let mut cleanup = self.shared.cleanup.lock().unwrap();
        if let Some(child) = cleanup.as_mut()
            && let Err(error) = child.terminate()
        {
            diagnostics::record("pane.cleanup", Some(&self.shared.pane_id), "failed");
            return Err(error);
        }
        cleanup.take();
        drop(cleanup);
        let mut published = self.shared.published.lock().unwrap();
        if published.lifecycle == "fault" {
            // Keep the original diagnostic available after successful resource cleanup.
            published.lifecycle = "terminated".into();
        }
        drop(published);
        self.shared.changes.notify();
        if let Some(notify) = self.shared.on_finish.lock().unwrap().clone() {
            notify();
        }
        diagnostics::record("pane.cleanup", Some(&self.shared.pane_id), "completed");
        Ok(CommandOutcome::Completed)
    }
    fn cancel_clipboard(&self, view: Option<&str>) {
        let mut pending = self.shared.clipboard.lock().unwrap();
        if pending
            .as_ref()
            .is_some_and(|p| view.is_none_or(|id| p.info.view_id == id))
            && let Some(wait) = pending.take()
        {
            let _ = wait.response.try_send(ClipboardResponse::denied());
            drop(pending);
            self.shared.changes.notify();
        }
    }
    fn check_request_client(
        &self,
        request: &Request,
        client: Option<&Arc<registry::sessions::ClientLease>>,
    ) -> Result<()> {
        if let Some(client) = client {
            client.ensure_active()?;
        }
        let view = match request {
            Request::Inspect
            | Request::Attach { .. }
            | Request::AttachDeferred { .. }
            | Request::Shutdown => None,
            Request::Update { view_id, .. }
            | Request::Activate { view_id, .. }
            | Request::Detach { view_id }
            | Request::Poll { view_id, .. }
            | Request::Pin { view_id, .. }
            | Request::Input { view_id, .. }
            | Request::Paste { view_id, .. }
            | Request::PasteContents { view_id, .. }
            | Request::Key { view_id, .. }
            | Request::Mouse { view_id, .. }
            | Request::Focus { view_id, .. }
            | Request::Scroll { view_id, .. }
            | Request::Select { view_id, .. }
            | Request::CopySelection { view_id }
            | Request::Search { view_id, .. }
            | Request::Clipboard { view_id, .. }
            | Request::Colors { view_id, .. }
            | Request::Terminate { view_id } => Some(view_id),
        };
        if let Some(view) = view {
            self.shared
                .authority
                .lock()
                .unwrap()
                .check_client(view, client)?;
        }
        Ok(())
    }
    fn detach_client_views(&self, client: &Arc<registry::sessions::ClientLease>) {
        let _policy = self.shared.view_policy.lock().unwrap();
        let ids = {
            let mut authority = self.shared.authority.lock().unwrap();
            let ids = authority
                .views
                .values()
                .filter(|view| {
                    view.client
                        .as_ref()
                        .is_some_and(|owner| Arc::ptr_eq(owner, client))
                })
                .map(|view| view.id.clone())
                .collect::<Vec<_>>();
            for id in &ids {
                let _ = authority.detach(id);
            }
            ids
        };
        for id in ids {
            revoke_paste(&self.shared, Some(&id));
            self.cancel_clipboard(Some(&id));
            self.shared
                .selection_revoked
                .lock()
                .unwrap()
                .insert(id.clone());
            let mut published = self.shared.published.lock().unwrap();
            published.selections.remove(&id);
            published.searches.remove(&id);
            drop(published);
            self.shared.delta_frames.lock().unwrap().remove(&id);
        }
        self.shared.changes.notify();
        let _ = self.shared.resize_wake.try_send(());
    }
    /// Dispatch a trusted in-process request, enforcing its view policy.
    /// Admission and PTY write receipts do not prove application consumption; never replay ambiguous failures.
    pub fn request(&self, request: Request) -> Result<Payload> {
        self.request_for_client(request, None)
    }
    fn request_for_client(
        &self,
        request: Request,
        client: Option<Arc<registry::sessions::ClientLease>>,
    ) -> Result<Payload> {
        self.request_authorized(request, client, None)
    }
    pub(crate) fn request_control(
        &self,
        request: Request,
        control: &ControlLease,
    ) -> Result<Payload> {
        self.request_authorized(request, None, Some(control.clone()))
    }
    fn request_authorized(
        &self,
        request: Request,
        client: Option<Arc<registry::sessions::ClientLease>>,
        control: Option<ControlLease>,
    ) -> Result<Payload> {
        if let Some(control) = &control {
            control.ensure_active()?;
        }
        self.check_request_client(&request, client.as_ref())?;
        let command = |mutation| self.command_authorized(mutation, client.clone(), control.clone());
        if self.shared.forgotten.load(Ordering::Acquire) {
            bail!("pane was forgotten");
        }
        match &request {
            Request::Detach { view_id } => revoke_paste(&self.shared, Some(view_id)),
            Request::Update { view_id, spec } | Request::Activate { view_id, spec }
                if !spec.input || !spec.clipboard || !spec.visible =>
            {
                revoke_paste(&self.shared, Some(view_id))
            }
            Request::Shutdown => self.prepare_termination(),
            Request::Terminate { view_id } => {
                self.shared.authority.lock().unwrap().input(view_id)?;
                self.prepare_termination();
            }
            _ => {}
        }
        match &request {
            Request::Inspect => return self.snapshot(&request, client.as_ref()),
            Request::Poll {
                view_id,
                resources,
                snapshot_after,
                wait_ms,
                scene_encoding,
                ..
            } => {
                if scene_encoding.as_deref().is_some_and(|encoding| {
                    encoding != "planus_v1" && encoding != bkpr_protocol::SOURCES_SCENE_ENCODING
                }) {
                    bail!("unsupported scene encoding");
                }
                if resources.len() > 1024 {
                    bail!("image receipt limit");
                }
                {
                    let mut authority = self.shared.authority.lock().unwrap();
                    authority.check_client(view_id, client.as_ref())?;
                    authority.touch(view_id)?;
                }
                self.shared.changes.wait(*snapshot_after, *wait_ms);
                return self.snapshot(&request, client.as_ref());
            }
            Request::Detach { view_id } => self.cancel_clipboard(Some(view_id)),
            Request::Update { view_id, spec } | Request::Activate { view_id, spec }
                if !spec.clipboard || !spec.visible =>
            {
                self.cancel_clipboard(Some(view_id))
            }
            _ => {}
        }
        // Clipboard responses must bypass command serialization while feed is synchronously waiting.
        if let Request::Clipboard {
            view_id,
            request_id,
            response,
        } = request
        {
            if response
                .contents
                .iter()
                .map(|c| c.data.len())
                .sum::<usize>()
                > MAX_INPUT_BYTES
            {
                bail!("clipboard payload limit");
            }
            let authority = self.shared.authority.lock().unwrap();
            authority.clipboard(&view_id)?;
            let mut pending = self.shared.clipboard.lock().unwrap();
            let wait = pending.as_ref().context("clipboard request expired")?;
            if wait.info.view_id != view_id || wait.info.request_id != request_id {
                bail!("clipboard grant mismatch");
            }
            let wait = pending.take().unwrap();
            let result = wait
                .response
                .try_send(response)
                .context("clipboard request expired");
            drop(pending);
            drop(authority);
            self.shared.changes.notify();
            result?;
            return Ok(Payload::Control(json!({"accepted":true})));
        }
        let activity = match &request {
            Request::Attach { spec } if spec.visible && (spec.interactive || spec.clipboard) => {
                Some(authority::next_activity())
            }
            Request::AttachDeferred { .. }
            | Request::Activate { .. }
            | Request::Focus { focused: true, .. } => Some(authority::next_activity()),
            Request::Key { event, .. }
                if client.is_some() && event.action == bkpr_protocol::KeyAction::Press =>
            {
                Some(authority::next_activity())
            }
            Request::Mouse { event, .. }
                if client.is_some() && event.action == bkpr_protocol::MouseAction::Press =>
            {
                Some(authority::next_activity())
            }
            _ => None,
        };
        let is_policy = matches!(
            &request,
            Request::Attach { .. }
                | Request::AttachDeferred { .. }
                | Request::Update { .. }
                | Request::Activate { .. }
                | Request::Pin { .. }
                | Request::Detach { .. }
        );
        let _policy = if is_policy {
            Some(self.shared.view_policy.lock().unwrap())
        } else {
            None
        };
        #[cfg(all(test, target_os = "linux"))]
        if !is_policy
            && control.is_some()
            && let Some(entered) = self.shared.control_request_wait.lock().unwrap().take()
        {
            let _ = entered.send(());
        }
        let _serial = if is_policy {
            None
        } else {
            Some(self.shared.requests.lock().unwrap())
        };
        // A policy request may have cloned this runtime before PaneForget committed.
        if self.shared.forgotten.load(Ordering::Acquire) {
            bail!("pane was forgotten");
        }
        self.check_request_client(&request, client.as_ref())?;
        if let Some(control) = &control {
            control.ensure_active()?;
        }
        match request {
            Request::Inspect | Request::Poll { .. } => {
                unreachable!()
            }
            Request::Attach { .. } | Request::AttachDeferred { .. } => {
                let mut authority = self.shared.authority.lock().unwrap();
                let id = match request {
                    Request::Attach { spec } => {
                        authority.attach_at(spec, client, activity.unwrap_or(0))?
                    }
                    Request::AttachDeferred { spec } => authority.attach_deferred(
                        spec,
                        client.context("deferred activation requires a registered client")?,
                        activity.expect("deferred attach activity"),
                    )?,
                    _ => unreachable!(),
                };
                drop(authority);
                self.shared.changes.notify();
                // This acknowledges desired policy, not an applied native resize.
                // A completed retained scene has no receiver and remains viewable.
                let _ = self.shared.resize_wake.try_send(());
                Ok(json!({"view_id":id,"pane_id":self.shared.pane_id}))
            }
            Request::Update { view_id, spec } | Request::Activate { view_id, spec } => {
                let hidden = !spec.visible;
                let mut authority = self.shared.authority.lock().unwrap();
                authority.update(&view_id, spec, activity)?;
                if hidden {
                    self.shared
                        .selection_revoked
                        .lock()
                        .unwrap()
                        .insert(view_id.clone());
                    self.shared
                        .published
                        .lock()
                        .unwrap()
                        .selections
                        .remove(&view_id);
                    self.shared
                        .published
                        .lock()
                        .unwrap()
                        .searches
                        .remove(&view_id);
                }
                drop(authority);
                self.shared.changes.notify();
                let _ = self.shared.resize_wake.try_send(());
                Ok(json!({"updated":true}))
            }
            Request::Detach { view_id } => {
                self.shared.authority.lock().unwrap().detach(&view_id)?;
                self.shared
                    .selection_revoked
                    .lock()
                    .unwrap()
                    .remove(&view_id);
                self.shared
                    .published
                    .lock()
                    .unwrap()
                    .selections
                    .remove(&view_id);
                self.shared
                    .published
                    .lock()
                    .unwrap()
                    .searches
                    .remove(&view_id);
                self.shared.delta_frames.lock().unwrap().remove(&view_id);
                self.shared.changes.notify();
                let _ = self.shared.resize_wake.try_send(());
                Ok(json!({"detached":true}))
            }
            Request::Pin { view_id, size } => {
                let size = {
                    let mut a = self.shared.authority.lock().unwrap();
                    a.pin(&view_id, size)?;
                    a.owner().map(|(_, size)| size)
                };
                self.shared.changes.notify();
                let _ = self.shared.resize_wake.try_send(());
                Ok(json!({"pinned":size}))
            }
            Request::Input { view_id, data } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                if data.len() > MAX_INPUT_BYTES {
                    bail!("input payload limit");
                }
                Ok(command(Mutation::Raw(view_id, data))?.response())
            }
            Request::Paste { view_id, data } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                if data.len() > MAX_INPUT_BYTES {
                    bail!("input payload limit");
                }
                Ok(command(Mutation::Paste(view_id, data))?.response())
            }
            Request::PasteContents {
                view_id,
                contents,
                location,
                allow_unsafe,
            } => {
                {
                    let a = self.shared.authority.lock().unwrap();
                    a.input(&view_id)?;
                    a.clipboard(&view_id)?;
                }
                if contents.len() > 16
                    || contents.iter().map(|c| c.data.len()).sum::<usize>() > MAX_INPUT_BYTES
                {
                    bail!("paste payload limits");
                }
                Ok(command(Mutation::PasteContents(
                    view_id,
                    contents,
                    location,
                    allow_unsafe,
                ))?
                .response())
            }
            Request::Key { view_id, event } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                Ok(command(Mutation::Key(view_id, event, activity))?.response())
            }
            Request::Mouse { view_id, event } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                Ok(command(Mutation::Mouse(view_id, event, activity))?.response())
            }
            Request::Focus { view_id, .. } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                Ok(command(Mutation::Focus(view_id, activity))?.response())
            }
            Request::Scroll { view_id, delta } => {
                self.shared
                    .authority
                    .lock()
                    .unwrap()
                    .views
                    .get(&view_id)
                    .context("stale view")?;
                command(Mutation::Scroll { view_id, delta })?;
                Ok(json!({"scrolled":true}))
            }
            Request::Search { view_id, action } => {
                if let SearchAction::Query { text } = &action {
                    ensure!(
                        text.len() <= MAX_SEARCH_BYTES,
                        "search query exceeds byte limit"
                    );
                }
                let inspection_epoch = selection::visible(&self.shared, &view_id, None)?;
                let result = command(Mutation::Search {
                    view_id: view_id.clone(),
                    inspection_epoch,
                    action,
                })?
                .response();
                selection::visible(&self.shared, &view_id, Some(inspection_epoch))?;
                Ok(result)
            }
            Request::Select { view_id, event } => {
                let inspection_epoch = selection::visible(&self.shared, &view_id, None)?;
                command(Mutation::Select {
                    view_id,
                    inspection_epoch,
                    event,
                })?;
                Ok(json!({"selected":true}))
            }
            Request::CopySelection { view_id } => {
                let inspection_epoch = selection::visible(&self.shared, &view_id, None)?;
                let response = command(Mutation::CopySelection {
                    view_id: view_id.clone(),
                    inspection_epoch,
                })?
                .response();
                // Native formatting is pane-local and does not block policy
                // acceptance. Reject results whose originating policy retired.
                selection::visible(&self.shared, &view_id, Some(inspection_epoch))?;
                Ok(response)
            }
            Request::Colors {
                view_id,
                foreground,
                background,
                cursor,
                palette,
                ansi,
                observed_ansi,
            } => {
                self.shared
                    .authority
                    .lock()
                    .unwrap()
                    .require_color_owner(&view_id)?;
                let palette = palette
                    .map(|palette| {
                        palette
                            .into_boxed_slice()
                            .try_into()
                            .map_err(|_| anyhow::anyhow!("palette must contain 256 colors"))
                    })
                    .transpose()?;
                command(Mutation::Colors(ColorUpdate {
                    view_id,
                    foreground,
                    background,
                    cursor,
                    palette,
                    ansi,
                    observed_ansi,
                }))?;
                Ok(json!({"updated":true}))
            }
            Request::Terminate { view_id } => {
                self.shared.authority.lock().unwrap().input(&view_id)?;
                self.cancel_clipboard(None);
                let completed = matches!(command(Mutation::Terminate)?, CommandOutcome::Completed);
                Ok(json!({"terminated":!completed,"already_completed":completed}))
            }
            Request::Shutdown => {
                self.cancel_clipboard(None);
                let completed = matches!(command(Mutation::Shutdown)?, CommandOutcome::Completed);
                self.shared.changes.notify();
                Ok(json!({"shutdown":true,"already_completed":completed}))
            }
            Request::Clipboard { .. } => unreachable!(),
        }
        .map(Payload::Control)
    }
    fn snapshot(
        &self,
        request: &Request,
        client: Option<&Arc<registry::sessions::ClientLease>>,
    ) -> Result<Payload> {
        let (view, after, frame_after, resources, row_deltas) = match request {
            Request::Inspect => (None, 0, 0, &[][..], false),
            Request::Poll {
                view_id,
                after,
                frame_after,
                resources,
                row_deltas,
                ..
            } => (
                Some(view_id.as_str()),
                *after,
                *frame_after,
                resources.as_slice(),
                *row_deltas,
            ),
            _ => unreachable!("only inspection requests produce pane snapshots"),
        };
        if resources.len() > 1024 {
            bail!("image receipt limit");
        }
        #[cfg(all(test, target_os = "linux"))]
        {
            let barrier = self.shared.snapshot_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier
                    .entered
                    .send(())
                    .context("snapshot test barrier receiver closed")?;
                barrier
                    .resume
                    .recv_timeout(Duration::from_secs(10))
                    .context("snapshot test barrier was not released")?;
            }
        }
        // Capture the token before the state: concurrent updates can cause an
        // extra response, but can never be hidden behind a newer change token.
        let snapshot_revision = self.shared.changes.revision();
        let (
            size_owner,
            lease_generation,
            views,
            frame,
            baseline,
            revision,
            pid,
            lifecycle,
            exit_code,
            error,
            status,
            program_identity,
            events,
            event_sequence,
            selection,
            search,
            color_overrides,
        ) = {
            let mut authority = self.shared.authority.lock().unwrap();
            if let Some(client) = client {
                client.ensure_active()?;
            }
            if let Some(id) = view {
                authority.check_client(id, client)?;
                authority.touch(id)?;
            }
            let published = self.shared.published.lock().unwrap();
            let frame = view
                .and_then(|id| published.scroll_frames.get(id))
                .or(published.frame.as_ref())
                .cloned();
            let baseline = if row_deltas
                && let Some(id) = view
                && let Some(frame) = &frame
            {
                self.shared
                    .delta_frames
                    .lock()
                    .unwrap()
                    .insert(id.to_owned(), (published.revision, frame.clone()))
            } else {
                None
            };
            (
                authority.owner().map(|(id, size)| (id.to_owned(), size)),
                authority.generation,
                authority
                    .views
                    .values()
                    .map(|view| view.snapshot())
                    .collect::<Vec<_>>(),
                frame,
                baseline,
                published.revision,
                published.pid,
                published.lifecycle.clone(),
                published.exit_code,
                published.error.clone(),
                published.status.clone(),
                published.program_identity.clone(),
                published
                    .events
                    .iter()
                    .filter(|event| event.sequence > after)
                    .cloned()
                    .collect::<Vec<_>>(),
                published.event_sequence,
                view.and_then(|id| {
                    authority
                        .views
                        .get(id)
                        .filter(|view| view.spec.visible)
                        .and_then(|view| {
                            published
                                .selections
                                .get(id)
                                .filter(|(epoch, _)| *epoch == view.inspection_epoch)
                                .map(|(_, selection)| selection.clone())
                        })
                }),
                view.and_then(|id| {
                    authority
                        .views
                        .get(id)
                        .filter(|view| view.spec.visible)
                        .and_then(|view| {
                            published
                                .searches
                                .get(id)
                                .filter(|(epoch, _)| *epoch == view.inspection_epoch)
                                .map(|(_, snapshot)| snapshot.clone())
                        })
                }),
                published.color_overrides,
            )
        };
        let (clipboard, clipboard_pending) = {
            let pending = self.shared.clipboard.lock().unwrap();
            (
                pending
                    .as_ref()
                    .filter(|wait| view == Some(wait.info.view_id.as_str()))
                    .map(|wait| wait.info.clone()),
                pending.is_some(),
            )
        };
        let writer = self.shared.writer.lock().unwrap().clone();
        let writer = writer.as_ref().map(|writer| writer.snapshot());
        let image_refs = frame
            .as_ref()
            .map(|frame| frame.image_keys())
            .unwrap_or_default();
        let changed_frame = frame.as_deref().filter(|_| frame_after != revision);
        let scene = changed_frame
            .map(|frame| {
                if matches!(request, Request::Poll { scene_encoding: Some(encoding), .. }
                    if encoding == bkpr_protocol::SOURCES_SCENE_ENCODING)
                {
                    scene_wire::encode_with_sources(
                        frame,
                        revision,
                        baseline.as_ref(),
                        frame_after,
                        resources,
                    )
                } else {
                    scene_wire::encode(frame, revision, baseline.as_ref(), frame_after, resources)
                }
            })
            .transpose()?
            .map(Into::into);
        let metadata = serde_json::to_value(PaneSnapshot {
            pane_id: self.shared.pane_id.as_str(),
            pid,
            revision,
            snapshot_revision,
            frame: None,
            image_refs,
            resource_protocol: 1,
            writer,
            lifecycle,
            exit_code,
            error,
            program_status: status,
            program_identity,
            events,
            event_sequence,
            size_owner: size_owner.map(|(view_id, size)| SizeOwner { view_id, size }),
            lease_generation,
            views,
            clipboard,
            clipboard_pending,
            selection,
            search,
            capabilities: PaneCapabilities {
                sixel: false,
                normalized_frames: true,
                native_mouse_reporting: true,
                clipboard_timeout_ms: CLIPBOARD_TIMEOUT.as_millis().try_into()?,
                view_timeout_ms: 10000,
                poll_wait_max_ms: 1000,
                row_deltas: true,
                scene_encodings: ["planus_v1", bkpr_protocol::SOURCES_SCENE_ENCODING],
            },
            color_overrides: Some(color_overrides),
        })?;
        Ok(Payload::Pane(PanePayload { metadata, scene }))
    }
}
fn revoke_paste(shared: &Shared, view: Option<&str>) {
    let mut grants = shared.paste.lock().unwrap();
    let ids = grants
        .origins
        .iter()
        .filter(|(_, origin)| view.is_none_or(|view| origin.view_id == view))
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    for id in ids {
        grants.origins.remove(&id);
        grants.revoked.push(id);
    }
}
fn prepare_home(home: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !home.is_absolute() {
        bail!("isolated HOME must be absolute");
    }
    if home.exists()
        && !home.join(".bkpr-native-home").is_file()
        && std::fs::read_dir(home)?.next().is_some()
    {
        bail!("refusing nonempty HOME without native isolation marker");
    }
    std::fs::create_dir_all(home)?;
    std::fs::write(
        home.join(".bkpr-native-home"),
        b"isolated native pane runtime\n",
    )?;
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
    for dir in ["config", "cache", "data", "state", "runtime"] {
        std::fs::create_dir_all(home.join(dir))?;
        std::fs::set_permissions(home.join(dir), std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn publish(terminal: &mut Terminal, shared: &Shared) -> Result<()> {
    let views = {
        let authority = shared.authority.lock().unwrap();
        terminal.retain_scrollback_views(|view| authority.views.contains_key(view));
        authority.views.keys().cloned().collect::<Vec<_>>()
    };
    let (frame, color_overrides) = terminal.snapshot_with_color_overrides()?;
    let frame = Arc::new(frame);
    let mut cache = BTreeMap::new();
    cache.insert(0, frame.clone());
    let mut frames = BTreeMap::new();
    for id in &views {
        let offset = terminal.view_scrollback_offset(id)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = cache.entry(offset) {
            entry.insert(Arc::new(terminal.read_scrollback(offset)?));
        }
        frames.insert(id.clone(), cache[&offset].clone());
    }
    let selections = selection::snapshots(terminal, shared)?;
    let searches = search::snapshots(terminal, shared)?;
    {
        let mut authority = shared.authority.lock().unwrap();
        for id in views {
            if let Some(view) = authority.views.get_mut(&id) {
                view.scrollback_offset = frames[&id].scrollback_offset;
            }
        }
    }
    let mut p = shared.published.lock().unwrap();
    if shared.status_reset.swap(false, Ordering::AcqRel) {
        terminal.clear_program_status();
    }
    p.set_frame(frame)?;
    p.color_overrides = color_overrides;
    p.scroll_frames = frames;
    p.selections = selections;
    p.searches = searches;
    let status = terminal.program_status();
    let status_changed = p.set_status(status);
    p.revision += 1;
    drop(p);
    if status_changed {
        shared.notify_status_changed();
    }
    shared.changes.notify();
    Ok(())
}
/// Reuse the immutable live scene for just the input target. No PTY output or
/// whole-pane snapshot is needed to leave history; already-live input skips projection.
fn publish_live_input(terminal: &mut Terminal, shared: &Shared, id: &str) -> Result<()> {
    let mut authority = shared.authority.lock().unwrap();
    let Some(view) = authority.views.get_mut(id) else {
        return Ok(());
    };
    if view.scrollback_offset == 0 {
        return Ok(());
    }
    terminal.scroll_view(id, i64::MIN)?;
    view.scrollback_offset = 0;
    let selection = terminal.view_selection(id)?;
    let search = terminal.view_search(id)?;
    let mut published = shared.published.lock().unwrap();
    published.scroll_frames.remove(id);
    if let Some(snapshot) = selection {
        let value = (view.inspection_epoch, snapshot);
        if let Some(previous) = published.selections.get_mut(id) {
            *previous = value;
        } else {
            published.selections.insert(id.to_owned(), value);
        }
    } else {
        published.selections.remove(id);
    }
    if let Some(snapshot) = search {
        let value = (view.inspection_epoch, snapshot);
        if let Some(previous) = published.searches.get_mut(id) {
            *previous = value;
        } else {
            published.searches.insert(id.to_owned(), value);
        }
    } else {
        published.searches.remove(id);
    }
    published.revision += 1;
    drop(published);
    drop(authority);
    shared.changes.notify();
    Ok(())
}
fn route_effects(
    effects: Vec<Effect>,
    writer: &writer::Queue,
    shared: &Shared,
    output: Option<(&dyn portable_pty::MasterPty, u64)>,
) -> Result<()> {
    let mut replies = Vec::new();
    for effect in effects {
        match effect {
            Effect::PtyWrite(data) => {
                if replies.len().saturating_add(data.len()) > 2 * MAX_INPUT_BYTES {
                    bail!("terminal reply aggregate limit exceeded");
                }
                replies.extend(data);
            }
            effect => {
                if let Effect::Title(title) = &effect
                    && !title.is_empty()
                    && let Some((master, epoch)) = output
                    && let Some(observe) = shared.recovery_title_observer.get()
                    && shared.has_recovery_title_source()
                    && let Some(group) = master.process_group_leader()
                {
                    observe(shared, title, epoch, group);
                }
                let mut p = shared.published.lock().unwrap();
                let title_changed = if let Effect::Title(title) = &effect {
                    let title = (!title.is_empty()).then_some(title.as_str());
                    if p.title.as_deref() != title {
                        p.title = title.map(str::to_owned);
                        p.title_changed = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                p.event_sequence += 1;
                let sequence = p.event_sequence;
                p.events.push_back(Event { sequence, effect });
                if p.events.len() > 128 {
                    p.events.pop_front();
                }
                drop(p);
                if title_changed {
                    shared.notify_status_changed();
                }
                shared.changes.notify();
            }
        }
    }
    if !replies.is_empty() {
        writer.enqueue(replies, true)?;
    }
    Ok(())
}
fn pty_size(size: Size) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: (u32::from(size.cols) * size.cell_width).min(u16::MAX.into()) as u16,
        pixel_height: (u32::from(size.rows) * size.cell_height).min(u16::MAX.into()) as u16,
    }
}
fn reconcile_size(
    master: &dyn portable_pty::MasterPty,
    terminal: &mut Terminal,
    shared: &Shared,
    current_size: &mut Size,
) -> Result<()> {
    let desired = {
        let authority = shared.authority.lock().unwrap();
        authority
            .owner()
            .filter(|(_, size)| *size != *current_size)
            .map(|(id, size)| {
                (
                    size,
                    authority.generation,
                    authority.views[id].client.clone(),
                )
            })
    };
    if let Some((size, generation, client)) = desired {
        #[cfg(test)]
        {
            let barrier = shared.resize_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier
                    .entered
                    .send(size)
                    .context("resize test barrier receiver closed")?;
                barrier
                    .resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .context("resize test barrier was not released")?;
            }
        }
        if shared.authority.lock().unwrap().generation != generation
            || client.as_ref().is_some_and(|client| !client.is_active())
        {
            return Ok(());
        }
        master.resize(pty_size(size))?;
        terminal.resize(size)?;
        *current_size = size;
    }
    Ok(())
}
fn run_pane(
    spec: SpawnSpec,
    shared: Arc<Shared>,
    commands: &crossbeam_channel::Receiver<Command>,
    resize_events: crossbeam_channel::Receiver<()>,
    ready: mpsc::SyncSender<std::result::Result<(), String>>,
    termination_reply: &mut Option<mpsc::SyncSender<CommandResult>>,
) -> Result<()> {
    let setup = (|| -> Result<_> {
        let pair = native_pty_system().openpty(pty_size(spec.size))?;
        let mut cmd = CommandBuilder::new(&spec.argv[0]);
        cmd.args(&spec.argv[1..]);
        if spec.isolated_environment {
            cmd.env_clear();
            cmd.env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            );
            cmd.env("LANG", "C.UTF-8");
            for (key, dir) in [
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_CACHE_HOME", "cache"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_STATE_HOME", "state"),
                ("XDG_RUNTIME_DIR", "runtime"),
            ] {
                cmd.env(key, spec.home.join(dir));
            }
        }
        if !spec.isolated_environment {
            environment::strip_parent_context(&mut cmd);
        }
        cmd.env("BKPR_PANE_ID", &shared.pane_id);
        if let Some((id, name)) = &shared.session {
            cmd.env("BKPR_SESSION_ID", id);
            cmd.env("BKPR_SESSION_NAME", name);
        }
        if let Some((id, name)) = &shared.workspace {
            cmd.env("BKPR_WORKSPACE_ID", id);
            cmd.env("BKPR_WORKSPACE_NAME", name);
        }
        if let Some(environment) = &shared.spawn_environment {
            cmd.env("BKPR_SOCKET", &environment.socket);
            cmd.env("BKPR_HARNESS_WRAPPER_DIR", &environment.wrappers);
            let mut paths = vec![environment.wrappers.clone()];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            ));
            cmd.env("PATH", std::env::join_paths(paths)?);
        }
        if !spec.isolated_environment
            && let Some(socket) = &shared.ssh_agent_socket
        {
            cmd.env("SSH_AUTH_SOCK", socket);
        } else if shared.session.is_some() {
            cmd.env_remove("SSH_AUTH_SOCK");
        }
        cmd.env("HOME", &spec.home);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        environment::configure_terminfo(&mut cmd, spec.isolated_environment);
        // SHELL describes the user's shell, not arbitrary argv[0] (eg. an editor).
        cmd.cwd(&spec.cwd);
        let terminal = Terminal::new(spec.size)?;
        #[cfg(target_os = "linux")]
        let _process_observation = harness_process::ObservationLease::acquire()?;
        let raw_child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let pid = raw_child.process_id();
        *shared.root.lock().unwrap() =
            pid.and_then(|pid| harness_process::process(pid as i32).ok().flatten());
        #[cfg(target_os = "linux")]
        let tree = pid
            .map(|pid| process_tree::Tree::new(pid, spec.isolated_process))
            .transpose()?;
        let child = OwnedChild {
            pid,
            inner: raw_child,
            cleaned: false,
            #[cfg(target_os = "linux")]
            tree,
            #[cfg(target_os = "linux")]
            exit_observed: false,
        };
        Ok((pair.master, child, terminal))
    })();
    let (master, child, mut terminal) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(format!("{e:#}")));
            return Err(e);
        }
    };
    let mut cleanup_owner = shared.cleanup.lock().unwrap();
    *cleanup_owner = Some(child);
    let child = cleanup_owner.as_mut().unwrap();
    let pid = child.pid;
    let fd = master
        .as_raw_fd()
        .context("pane runtime requires a native PTY descriptor")?;
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let changes = shared.changes.clone();
    let (writer_notify, writer_events) = crossbeam_channel::bounded(1);
    let (writer, writer_thread) = writer::Queue::start(
        master.take_writer()?,
        Box::new(move || {
            changes.notify();
            let _ = writer_notify.try_send(());
        }),
    )?;
    let mut writer_thread = Some(writer_thread);
    *shared.writer.lock().unwrap() = Some(writer.clone());
    let mut reader = master.try_clone_reader()?;
    let (output_tx, output) = crossbeam_channel::bounded::<(u64, Vec<u8>)>(64);
    let reader_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if reader_fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let reader_ready =
        unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(reader_fd) };
    let reader_stop = ReaderStop(Arc::new(AtomicBool::new(false)));
    let reader_cancel = reader_stop.0.clone();
    let reader_state = shared.clone();
    let reader_thread = thread::Builder::new()
        .name("bkpr-pty-reader".into())
        .spawn(move || {
            let mut buffer = [0; 16384];
            while !reader_cancel.load(Ordering::Acquire) {
                // A title queued before authority changes must not follow a new
                // binding when the terminal worker eventually drains this read.
                let epoch = reader_state.status_epoch.load(Ordering::Acquire);
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if output_tx.send((epoch, buffer[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        use std::os::fd::AsRawFd;
                        let mut ready = libc::pollfd {
                            fd: reader_ready.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        // Only cancellation has a timer; PTY output wakes immediately.
                        let result = unsafe { libc::poll(&mut ready, 1, 100) };
                        if result < 0
                            && std::io::Error::last_os_error().kind()
                                != std::io::ErrorKind::Interrupted
                        {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
    let status_state = Arc::downgrade(&shared);
    terminal.set_program_status_observer(Box::new(move |records, explicit| {
        if let Some(shared) = status_state.upgrade()
            && let Some(observer) = shared.status_observer.get()
        {
            observer(records, explicit);
        }
    }));
    let clipboard_state = shared.clone();
    terminal.set_clipboard_handler(Box::new(move |request| {
        let authority = clipboard_state.authority.lock().unwrap();
        if let Some(id) = request.paste_offer_id {
            let grants = clipboard_state.paste.lock().unwrap();
            let allowed = grants.origins.get(&id).is_some_and(|origin| {
                origin.expires > Instant::now()
                    && authority.input(&origin.view_id).is_ok()
                    && authority.clipboard(&origin.view_id).is_ok()
            });
            return if allowed {
                ClipboardResponse {
                    result: bkpr_protocol::ClipboardResult::Success,
                    contents: Vec::new(),
                    available: Vec::new(),
                    remember: false,
                }
            } else {
                ClipboardResponse::denied()
            };
        }
        let Some(view_id) = authority.clipboard_owner() else {
            return ClipboardResponse::denied();
        };
        let owner = authority
            .views
            .get(&view_id)
            .and_then(|view| view.client.clone());
        let (tx, rx) = mpsc::sync_channel(1);
        let request_id = Uuid::new_v4().to_string();
        *clipboard_state.clipboard.lock().unwrap() = Some(ClipboardWait {
            info: ClipboardPending {
                request_id: request_id.clone(),
                view_id: view_id.clone(),
                request,
            },
            response: tx,
        });
        drop(authority);
        clipboard_state.changes.notify();
        let response = rx
            .recv_timeout(CLIPBOARD_TIMEOUT)
            .unwrap_or_else(|_| ClipboardResponse::denied());
        let mut pending = clipboard_state.clipboard.lock().unwrap();
        if pending
            .as_ref()
            .is_some_and(|p| p.info.request_id == request_id)
        {
            *pending = None;
            clipboard_state.changes.notify();
        }
        drop(pending);
        if owner.as_ref().is_some_and(|owner| !owner.is_active()) {
            return ClipboardResponse::denied();
        }
        let authority = clipboard_state.authority.lock().unwrap();
        if authority.clipboard(&view_id).is_err() {
            return ClipboardResponse::denied();
        }
        response
    }));
    {
        let mut p = shared.published.lock().unwrap();
        p.pid = pid;
        p.lifecycle = "running".into();
        p.set_frame(Arc::new(terminal.snapshot()?))?;
        p.revision += 1;
    }
    shared.changes.notify();
    let _ = ready.send(Ok(()));
    let result = (|| -> Result<()> {
        let mut eof = false;
        let clock = Instant::now();
        let mut next_image_tick = None;
        let mut current_size = spec.size;
        let mut colors = AppliedColors::default();
        let mut focused_view: Option<String> = None;
        let mut focus_activity = 0;
        let mut pending_output = None;
        let no_output = crossbeam_channel::never();
        loop {
            let mut dirty = false;
            let stale = shared.authority.lock().unwrap().expire(Instant::now());
            for view in &stale {
                revoke_paste(&shared, Some(view));
                shared.selection_revoked.lock().unwrap().remove(view);
                shared.delta_frames.lock().unwrap().remove(view);
            }
            {
                let mut grants = shared.paste.lock().unwrap();
                for id in std::mem::take(&mut grants.revoked) {
                    terminal.cancel_paste_offer(id);
                }
                let expired = grants
                    .origins
                    .iter()
                    .filter(|(id, origin)| {
                        origin.expires <= Instant::now() || !terminal.has_paste_offer(**id)
                    })
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>();
                for id in expired {
                    grants.origins.remove(&id);
                    terminal.cancel_paste_offer(id);
                }
            }
            if !stale.is_empty() {
                shared.changes.notify();
                reconcile_size(&*master, &mut terminal, &shared, &mut current_size)?;
                route_effects(terminal.drain_effects()?, &writer, &shared, None)?;
                dirty = true;
            }
            // A bounded drain gives controls a turn even under an output flood.
            for _ in 0..16 {
                if writer.congested() {
                    break;
                }
                let next = pending_output.take().map_or_else(|| output.try_recv(), Ok);
                match next {
                    Ok((epoch, bytes)) => {
                        {
                            let _published = shared.published.lock().unwrap();
                            if shared.status_reset.swap(false, Ordering::AcqRel) {
                                terminal.clear_program_status();
                            }
                            let epoch = shared.status_epoch.load(Ordering::Acquire);
                            shared.status_feed_epoch.store(epoch, Ordering::Release);
                        }
                        route_effects(
                            terminal.feed(&bytes)?,
                            &writer,
                            &shared,
                            Some((&*master, epoch)),
                        )?;
                        dirty = true;
                    }
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        eof = true;
                        break;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                }
            }
            search::retire(&mut terminal, &shared);
            if let Some((id, epoch, moved)) = terminal.advance_search()? {
                if moved {
                    dirty = true;
                } else {
                    search::publish(&mut terminal, &shared, &id, epoch)?;
                }
            }
            let now = clock.elapsed().as_millis().min(u64::MAX.into()) as u64;
            if dirty || next_image_tick.is_some_and(|deadline| now >= deadline) {
                next_image_tick = terminal.tick_images(now)?;
                dirty = true;
            }
            if terminal
                .sync_output_remaining()
                .is_some_and(|remaining| remaining.is_zero())
            {
                dirty = true;
            }
            if dirty {
                publish(&mut terminal, &shared)?;
            }
            // Maintenance is bounded separately from readiness. Output and writer
            // progress wake the worker instead of waiting for the command timer.
            let mut wait = Duration::from_millis(100);
            if terminal.has_search_work()? {
                wait = wait.min(Duration::from_millis(1));
            }
            if let Some(remaining) = terminal.sync_output_remaining() {
                wait = wait.min(remaining);
            }
            if let Some(deadline) = next_image_tick {
                wait = wait.min(Duration::from_millis(deadline.saturating_sub(now)));
            }
            let readable = if eof || writer.congested() || pending_output.is_some() {
                &no_output
            } else {
                &output
            };
            let command = crossbeam_channel::select_biased! {
                recv(resize_events) -> _ => {
                    reconcile_size(&*master, &mut terminal, &shared, &mut current_size)?;
                    route_effects(terminal.drain_effects()?, &writer, &shared, None)?;
                    publish(&mut terminal, &shared)?;
                    None
                },
                recv(commands) -> command => Some(command),
                recv(writer_events) -> _ => None,
                recv(readable) -> bytes => {
                    match bytes {
                        Ok(bytes) => pending_output = Some(bytes),
                        Err(_) => eof = true,
                    }
                    None
                },
                default(wait) => None,
            };
            match command {
                Some(Ok(command)) => {
                    if let Some(control) = &command.control
                        && let Err(error) = control.ensure_active()
                    {
                        let _ = command.result.send(Err(format!("{error:#}")));
                        continue;
                    }
                    // Already accepted releases keep their cleanup/origin semantics;
                    // new input and queued callbacks cannot outlive an attachment.
                    if command
                        .client
                        .as_ref()
                        .is_some_and(|client| !client.is_active())
                        && !release_cleanup(&command.mutation)
                    {
                        let _ = command
                            .result
                            .send(Err("client attachment detached before execution".into()));
                        continue;
                    }
                    if matches!(&command.mutation, Mutation::Terminate | Mutation::Shutdown) {
                        if matches!(&command.mutation, Mutation::Terminate) {
                            let before_terminate = shared.before_terminate.lock().unwrap().clone();
                            if let Some(before_terminate) = before_terminate
                                && let Err(error) = before_terminate()
                            {
                                let _ = command.result.send(Err(format!("{error:#}")));
                                continue;
                            }
                        }
                        *termination_reply = Some(command.result);
                        // portable-pty's writer Drop emits LF/VEOF. Reap the
                        // process first so closing cannot type into a live app.
                        child.terminate()?;
                        writer.stop();
                        let status = child
                            .try_wait()?
                            .context("terminated child has no exit status")?;
                        terminal.program_exited();
                        publish(&mut terminal, &shared)?;
                        let mut published = shared.published.lock().unwrap();
                        published.exit_code = Some(status.exit_code());
                        published.lifecycle = "terminating".into();
                        published.selections.clear();
                        published.searches.clear();
                        drop(published);
                        shared.changes.notify();
                        break;
                    }
                    // Observe execution exit before accepting native input, not only
                    // at the end of the turn after it could have reached a dead PTY.
                    let status = match child.try_wait().and_then(|status| {
                        if status.is_some() {
                            child.terminate()?;
                        }
                        Ok(status)
                    }) {
                        Ok(status) => status,
                        Err(error) => {
                            let _ = command.result.send(Err(format!("{error:#}")));
                            return Err(error);
                        }
                    };
                    if let Some(status) = status {
                        terminal.program_exited();
                        let mut published = shared.published.lock().unwrap();
                        published.exit_code = Some(status.exit_code());
                        let program_status = terminal.program_status();
                        let status_changed = published.set_status(program_status);
                        let complete = eof && terminal.sync_output_remaining().is_none();
                        published.lifecycle = if complete { "exited" } else { "draining" }.into();
                        published.selections.clear();
                        published.searches.clear();
                        let outcome = completed_command(&published, &command.mutation);
                        drop(published);
                        if status_changed {
                            shared.notify_status_changed();
                        }
                        shared.changes.notify();
                        let _ = command.result.send(outcome);
                        if complete {
                            break;
                        }
                        continue;
                    }
                    let needs_publish = matches!(&command.mutation, Mutation::Scroll { .. });
                    let mut publish_colors = false;
                    let mut live_input_view = None;
                    let outcome = (|| -> Result<CommandOutcome> {
                        let cleanup = release_cleanup(&command.mutation);
                        let validate_client = || {
                            if let Some(control) = &command.control {
                                control.ensure_active()?;
                            }
                            if !cleanup
                                && command
                                    .client
                                    .as_ref()
                                    .is_some_and(|client| !client.is_active())
                            {
                                bail!("client attachment detached before input acceptance");
                            }
                            Ok(())
                        };
                        let enqueue = |bytes, barrier, view_id: Option<&str>| {
                            validate_client()?;
                            // Policy updates bypass request serialization. Recheck the
                            // exact target at the native acceptance boundary as well.
                            let authority = view_id.map(|_| shared.authority.lock().unwrap());
                            if !cleanup && let Some(view_id) = view_id {
                                authority.as_ref().unwrap().input(view_id)?;
                            }
                            writer.enqueue(bytes, barrier)
                        };
                        let mut enqueue_interactive =
                            |terminal: &mut Terminal,
                             view_id: &str,
                             mut bytes: Vec<u8>,
                             activity: Option<u64>| {
                                validate_client()?;
                                let mut authority = shared.authority.lock().unwrap();
                                if !cleanup {
                                    authority.input(view_id)?;
                                }
                                let fresh = activity.filter(|activity| {
                                    *activity > focus_activity && authority.focus_eligible(view_id)
                                });
                                let take_focus =
                                    fresh.is_some() && focused_view.as_deref() != Some(view_id);
                                if take_focus {
                                    let mut focus = terminal.encode_focus(true)?;
                                    if !focus.is_empty() {
                                        focus.append(&mut bytes);
                                        bytes = focus;
                                    }
                                }
                                let write = writer.enqueue(bytes, false)?;
                                let activated = activity.is_some_and(|activity| {
                                    authority.activate_view(view_id, activity)
                                });
                                if let Some(activity) = fresh {
                                    authority.take_deferred_activation(view_id);
                                    if take_focus {
                                        focused_view = Some(view_id.to_owned());
                                    }
                                    authority.set_terminal_focus(Some(view_id), activity);
                                    focus_activity = activity;
                                }
                                drop(authority);
                                if activated {
                                    let _ = shared.resize_wake.try_send(());
                                    shared.changes.notify();
                                }
                                Ok::<_, anyhow::Error>(write)
                            };
                        let mut write_id = None;
                        match command.mutation {
                            Mutation::Colors(update) => {
                                let palette = colors.target_palette(&update);
                                let (changed, report) = {
                                    let authority = shared.authority.lock().unwrap();
                                    authority
                                        .check_client(&update.view_id, command.client.as_ref())?;
                                    authority.require_color_owner(&update.view_id)?;
                                    colors.apply(
                                        &mut terminal,
                                        &writer,
                                        update,
                                        palette.as_ref(),
                                    )?
                                };
                                if let Some(report) = report {
                                    report.commit();
                                }
                                publish_colors = changed;
                                return Ok(CommandOutcome::Applied(None));
                            }
                            Mutation::Raw(view_id, data) => {
                                let nonempty = !data.is_empty();
                                write_id = Some(enqueue(data, false, Some(&view_id))?);
                                if nonempty {
                                    live_input_view = Some(view_id);
                                }
                            }
                            Mutation::Paste(view_id, data) => {
                                let nonempty = !data.is_empty();
                                let bytes = terminal.encode_paste(&data)?;
                                if !bytes.is_empty() {
                                    write_id = Some(enqueue(bytes, false, Some(&view_id))?);
                                    if nonempty {
                                        live_input_view = Some(view_id);
                                    }
                                }
                            }
                            Mutation::PasteContents(view_id, contents, location, allow_unsafe) => {
                                let nonempty =
                                    contents.iter().any(|content| !content.data.is_empty());
                                let id = {
                                    let mut grants = shared.paste.lock().unwrap();
                                    if grants.origins.len()
                                        >= bkpr_terminal_engine::PASTE_OFFER_MAX_COUNT
                                    {
                                        bail!("pending paste grant limit");
                                    }
                                    grants.next = grants
                                        .next
                                        .checked_add(1)
                                        .context("paste grant ID exhausted")?;
                                    let id = grants.next;
                                    grants.origins.insert(
                                        id,
                                        PasteOrigin {
                                            view_id: view_id.clone(),
                                            expires: Instant::now()
                                                + bkpr_terminal_engine::PASTE_OFFER_TIMEOUT,
                                        },
                                    );
                                    id
                                };
                                let encoded =
                                    terminal.paste_contents(id, contents, location, allow_unsafe);
                                let accepted =
                                    encoded.map_err(anyhow::Error::from).and_then(|bytes| {
                                        if let Some(control) = &command.control {
                                            control.ensure_active()?;
                                        }
                                        if let Some(client) = &command.client {
                                            client.ensure_active()?;
                                        }
                                        if bytes.is_empty() {
                                            Ok(None)
                                        } else {
                                            enqueue(bytes, false, Some(&view_id)).map(Some)
                                        }
                                    });
                                if accepted.is_err() || !terminal.has_paste_offer(id) {
                                    shared.paste.lock().unwrap().origins.remove(&id);
                                    terminal.cancel_paste_offer(id);
                                }
                                write_id = accepted?;
                                if nonempty && write_id.is_some() {
                                    live_input_view = Some(view_id);
                                }
                            }
                            Mutation::Key(view_id, event, activity) => {
                                let bytes = terminal.encode_key(&event)?;
                                if !bytes.is_empty() {
                                    write_id = Some(enqueue_interactive(
                                        &mut terminal,
                                        &view_id,
                                        bytes,
                                        activity,
                                    )?);
                                    if event.action != bkpr_protocol::KeyAction::Release {
                                        live_input_view = Some(view_id);
                                    }
                                }
                            }
                            Mutation::Mouse(view_id, event, activity) => {
                                let bytes = terminal.encode_mouse(&event)?;
                                if !bytes.is_empty() {
                                    write_id = Some(enqueue_interactive(
                                        &mut terminal,
                                        &view_id,
                                        bytes,
                                        activity,
                                    )?);
                                }
                            }
                            Mutation::Focus(view_id, activity) => {
                                let is_current = focused_view.as_ref() == Some(&view_id);
                                validate_client()?;
                                let mut authority = shared.authority.lock().unwrap();
                                if let Some(activity) = activity {
                                    authority.input(&view_id)?;
                                    if authority.focus_eligible(&view_id) {
                                        let activity = authority
                                            .take_deferred_activation(&view_id)
                                            .unwrap_or(activity);
                                        if activity <= focus_activity {
                                            return Ok(CommandOutcome::Applied(None));
                                        }
                                        if !is_current {
                                            let bytes = terminal.encode_focus(true)?;
                                            if !bytes.is_empty() {
                                                write_id = Some(writer.enqueue(bytes, false)?);
                                            }
                                            focused_view = Some(view_id.clone());
                                        }
                                        authority.set_terminal_focus(Some(&view_id), activity);
                                        focus_activity = activity;
                                    }
                                } else if is_current {
                                    let bytes = terminal.encode_focus(false)?;
                                    if !bytes.is_empty() {
                                        write_id = Some(writer.enqueue(bytes, false)?);
                                    }
                                    focused_view = None;
                                    authority.set_terminal_focus(None, 0);
                                }
                            }
                            Mutation::Scroll { view_id, delta } => {
                                let mut authority = shared.authority.lock().unwrap();
                                let view =
                                    authority.views.get_mut(&view_id).context("stale view")?;
                                view.scrollback_offset = terminal.scroll_view(&view_id, delta)?;
                                view.last_seen = Instant::now();
                            }
                            Mutation::Select {
                                view_id,
                                inspection_epoch,
                                event,
                            } => {
                                let authority = shared.authority.lock().unwrap();
                                selection::visible_record(
                                    &authority,
                                    &view_id,
                                    Some(inspection_epoch),
                                )?;
                                selection::retire(&mut terminal, &shared, &authority);
                                let moved = terminal.select_view(&view_id, event)?;
                                drop(authority);
                                if moved {
                                    publish(&mut terminal, &shared)?;
                                } else {
                                    selection::publish(&mut terminal, &shared, &view_id)?;
                                }
                            }
                            Mutation::CopySelection {
                                view_id,
                                inspection_epoch,
                            } => {
                                selection::visible(&shared, &view_id, Some(inspection_epoch))?;
                                {
                                    let authority = shared.authority.lock().unwrap();
                                    selection::retire(&mut terminal, &shared, &authority);
                                }
                                let copied = terminal.copy_view_selection(&view_id)?;
                                selection::visible(&shared, &view_id, Some(inspection_epoch))?;
                                return Ok(CommandOutcome::Copied(copied));
                            }
                            Mutation::Search {
                                view_id,
                                inspection_epoch,
                                action,
                            } => {
                                selection::visible(&shared, &view_id, Some(inspection_epoch))?;
                                search::retire(&mut terminal, &shared);
                                let moved =
                                    terminal.search_view(&view_id, inspection_epoch, action)?;
                                selection::visible(&shared, &view_id, Some(inspection_epoch))?;
                                let generation = terminal.view_search_generation(&view_id);
                                if moved {
                                    publish(&mut terminal, &shared)?;
                                } else {
                                    search::publish(
                                        &mut terminal,
                                        &shared,
                                        &view_id,
                                        inspection_epoch,
                                    )?;
                                }
                                return Ok(CommandOutcome::Searched(generation));
                            }
                            Mutation::Terminate | Mutation::Shutdown => {}
                        }
                        if write_id.is_none() {
                            route_effects(terminal.drain_effects()?, &writer, &shared, None)?;
                            if needs_publish {
                                publish(&mut terminal, &shared)?;
                            }
                        }
                        Ok(CommandOutcome::Applied(write_id))
                    })();
                    // Once the writer accepts bytes, later projection/effect errors
                    // fault the worker; they must never report a retryable rejection.
                    let accepted = matches!(&outcome, Ok(CommandOutcome::Applied(Some(_))));
                    let after_acceptance = if publish_colors {
                        publish(&mut terminal, &shared)
                    } else if accepted {
                        (|| -> Result<()> {
                            if let Some(view_id) = live_input_view {
                                publish_live_input(&mut terminal, &shared, &view_id)?;
                            }
                            route_effects(terminal.drain_effects()?, &writer, &shared, None)
                        })()
                    } else {
                        Ok(())
                    };
                    let _ = command
                        .result
                        .send(outcome.map_err(|error| format!("{error:#}")));
                    after_acceptance?;
                }
                Some(Err(_)) => {
                    child.terminate()?;
                    break;
                }
                None => {}
            }
            if let Some(status) = child.try_wait()? {
                child.terminate()?;
                terminal.program_exited();
                let complete = eof && terminal.sync_output_remaining().is_none();
                let mut p = shared.published.lock().unwrap();
                let lifecycle = if complete { "exited" } else { "draining" };
                let status_changed =
                    p.exit_code != Some(status.exit_code()) || p.lifecycle != lifecycle;
                let program_status = terminal.program_status();
                let program_status_changed = p.set_status(program_status);
                p.exit_code = Some(status.exit_code());
                p.lifecycle = lifecycle.into();
                p.selections.clear();
                p.searches.clear();
                drop(p);
                if program_status_changed {
                    shared.notify_status_changed();
                }
                if status_changed {
                    shared.changes.notify();
                }
                if complete {
                    break;
                }
            }
        }
        Ok(())
    })();
    // Always tear down the owned session even on an engine/PTY error.
    let cleanup = child.terminate();
    if child.cleaned {
        cleanup_owner.take();
    }
    diagnostics::record(
        "pane.cleanup",
        Some(&shared.pane_id),
        if cleanup.is_ok() {
            "completed"
        } else {
            "failed"
        },
    );
    writer.stop();
    reader_stop.0.store(true, Ordering::Release);
    drop(master);
    drop(output);
    if let Some(handle) = writer_thread.take() {
        let _ = handle.join();
    }
    let _ = reader_thread.join();
    result.and(cleanup)
}
struct ReaderStop(Arc<AtomicBool>);
impl Drop for ReaderStop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
struct OwnedChild {
    inner: Box<dyn portable_pty::Child + Send + Sync>,
    pid: Option<u32>,
    cleaned: bool,
    #[cfg(target_os = "linux")]
    tree: Option<process_tree::Tree>,
    #[cfg(target_os = "linux")]
    exit_observed: bool,
}
impl OwnedChild {
    fn try_wait(&mut self) -> Result<Option<portable_pty::ExitStatus>> {
        #[cfg(target_os = "linux")]
        if !self.exit_observed
            && let Some(pid) = self.pid
        {
            // Keep the session leader's birth-bound /proc identity alive until the
            // final session observation. waitpid/Child::try_wait would reap it first,
            // losing same-session jobs already adopted by this multi-pane subreaper.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(error).context("observe owned child exit without reaping");
            }
            if unsafe { info.si_pid() } == 0 {
                return Ok(None);
            }
            if let Some(tree) = self.tree.as_mut() {
                tree.observe_exit()?;
            }
            self.exit_observed = true;
        }
        Ok(self.inner.try_wait()?)
    }
    fn terminate(&mut self) -> Result<()> {
        if self.cleaned {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(tree) = self.tree.as_mut() {
            tree.signal(libc::SIGHUP);
        }
        #[cfg(not(target_os = "linux"))]
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGHUP);
            }
        }
        let grace = Instant::now() + Duration::from_millis(250);
        while Instant::now() < grace {
            if self.try_wait()?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(4));
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            #[cfg(target_os = "linux")]
            if let Some(tree) = self.tree.as_mut() {
                tree.signal(libc::SIGKILL);
            }
            #[cfg(not(target_os = "linux"))]
            if let Some(pid) = self.pid {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let exited = self.try_wait()?.is_some();
            #[cfg(target_os = "linux")]
            let remaining = if let Some(tree) = self.tree.as_mut() {
                tree.remaining().context("observe owned process cleanup")?
            } else {
                0
            };
            #[cfg(not(target_os = "linux"))]
            let remaining = 0;
            if exited && remaining == 0 {
                self.cleaned = true;
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "owned process cleanup deadline exceeded; termination is incomplete (root_exited={exited}, owned_survivors={remaining})"
                );
            }
            thread::sleep(Duration::from_millis(4));
        }
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod control_lease_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(all(test, target_os = "linux"))]
mod process_exit_tests;

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use bkpr_protocol::{Cell, ColorSource, Cursor, CursorShape, Row, Style};

    fn frame() -> Frame {
        let cell = Cell {
            text: "a".into(),
            width: 1,
            style: Style {
                foreground: [255; 3],
                background: [0; 3],
                underline_color: [255; 3],
                foreground_source: ColorSource::Default,
                background_source: ColorSource::Default,
                underline_source: ColorSource::Default,
                bold: false,
                italic: false,
                faint: false,
                blink: false,
                inverse: false,
                invisible: false,
                strikethrough: false,
                overline: false,
                underline: 0,
            },
            hyperlink: None,
        };
        Frame {
            size: Size {
                cols: 2,
                rows: 2,
                cell_width: 8,
                cell_height: 16,
            },
            rows: vec![
                Row {
                    cells: vec![cell.clone(), cell.clone()],
                },
                Row {
                    cells: vec![cell.clone(), cell],
                },
            ],
            cursor: Cursor {
                x: 0,
                y: 0,
                visible: true,
                blinking: false,
                shape: CursorShape::Block,
                color: None,
            },
            foreground: [255; 3],
            background: [0; 3],
            palette: Vec::new(),
            images: Vec::new(),
            placements: Vec::new(),
            alternate_screen: false,
            mouse_reporting: false,
            scrollback_total: 2,
            scrollback_offset: 0,
        }
    }

    fn pane() -> Pane {
        let (commands, _) = crossbeam_channel::bounded(1);
        Pane {
            shared: Arc::new(Shared {
                authority: Mutex::new(Authority::default()),
                published: Mutex::new(Published {
                    frame: Some(Arc::new(frame())),
                    revision: 1,
                    lifecycle: "exited".into(),
                    ..Published::default()
                }),
                clipboard: Mutex::new(None),
                cleanup: Mutex::new(None),
                requests: Mutex::new(()),
                command_gate: Mutex::new(()),
                view_policy: Mutex::new(()),
                pane_id: "test-pane".into(),
                writer: Mutex::new(None),
                paste: Mutex::new(PasteGrants::default()),
                changes: Arc::new(SnapshotChanges::default()),
                delta_frames: Mutex::new(BTreeMap::new()),
                selection_revoked: Mutex::new(Default::default()),
                finished: AtomicBool::new(true),
                forgotten: AtomicBool::new(false),
                on_finish: Mutex::new(None),
                resize_wake: crossbeam_channel::bounded(1).0,
                root: Mutex::new(None),
                spawn_environment: None,
                ssh_agent_socket: None,
                session: None,
                workspace: None,
                status_reset: AtomicBool::new(false),
                status_epoch: std::sync::atomic::AtomicU64::new(0),
                status_feed_epoch: std::sync::atomic::AtomicU64::new(0),
                status_dirty: AtomicBool::new(false),
                status_wake: None,
                status_observer: std::sync::OnceLock::new(),
                recovery_title_observer: std::sync::OnceLock::new(),
                notification_capture: Mutex::new(Default::default()),
                resize_barrier: Mutex::new(None),
                #[cfg(target_os = "linux")]
                snapshot_barrier: Mutex::new(None),
                #[cfg(target_os = "linux")]
                control_request_wait: Mutex::new(None),
                before_terminate: Default::default(),
            }),
            commands,
        }
    }

    fn request(pane: &Pane, request: Value) -> Value {
        pane.request(serde_json::from_value(request).unwrap())
            .unwrap()
            .into_json()
            .unwrap()
    }

    fn pane_reply(pane: &Pane, request: Value) -> PanePayload {
        let Payload::Pane(reply) = pane
            .request(serde_json::from_value(request).unwrap())
            .unwrap()
        else {
            panic!("pane snapshot must keep its binary scene separate from control metadata");
        };
        assert!(reply.metadata.get("scene").is_none());
        assert!(reply.metadata["frame"].is_null());
        reply
    }

    #[test]
    fn native_poll_applies_deltas_and_recovers_after_lost_baselines() {
        let pane = pane();
        let attached = request(
            &pane,
            json!({
                "op":"attach", "size":frame().size,
                "visible":false, "interactive":false, "input":false, "clipboard":false,
            }),
        );
        let id = attached["view_id"].as_str().unwrap();
        let first = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "row_deltas":true, "scene_encoding":"planus_v1",
            }),
        );
        let mut actual = None;
        let mut revision = 0;
        scene_wire::decode(first.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut revision, &mut actual)
            .unwrap();
        assert_eq!(actual.as_ref(), Some(&frame()));
        let token = first.metadata["snapshot_revision"].as_u64().unwrap();
        let unchanged = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "snapshot_after":token,
                "frame_after":1, "row_deltas":true,
            }),
        );
        assert_eq!(unchanged.metadata["snapshot_revision"], token);
        assert!(unchanged.scene.is_none());

        let mut changed = frame();
        changed.rows[1].cells[0].text = "界".into();
        changed.rows[1].cells[0].width = 2;
        changed.rows[1].cells[1].text.clear();
        changed.rows[1].cells[1].width = 0;
        changed.cursor.y = 1;
        {
            let mut published = pane.shared.published.lock().unwrap();
            published.frame = Some(Arc::new(changed.clone()));
            published.revision = 2;
        }
        pane.shared.changes.notify();
        let delta = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "frame_after":1, "row_deltas":true,
            }),
        );
        scene_wire::decode(delta.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut revision, &mut actual)
            .unwrap();
        assert_eq!(revision, 2);
        assert_eq!(actual.as_ref(), Some(&changed));
        // A missed response must produce a full scene once its baseline is lost.
        let fallback = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "frame_after":1, "row_deltas":true,
            }),
        );
        let mut recovered = None;
        scene_wire::decode(fallback.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut 0, &mut recovered)
            .unwrap();
        assert_eq!(recovered.as_ref(), Some(&changed));
        let full = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "frame_after":1, "row_deltas":false,
            }),
        );
        recovered = None;
        scene_wire::decode(full.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut 0, &mut recovered)
            .unwrap();
        assert_eq!(recovered.as_ref(), Some(&changed));
        request(&pane, json!({"op":"detach", "view_id":id}));
        assert!(pane.shared.delta_frames.lock().unwrap().is_empty());
        assert!(
            pane.request(
                serde_json::from_value(json!({
                    "op":"poll", "view_id":id, "wait_ms":1000,
                }))
                .unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn native_inspect_keeps_full_frame_and_resources_while_poll_honors_receipts() {
        use bkpr_protocol::{Image, PixelFormat};
        let pane = pane();
        let mut expected = frame();
        expected.images = vec![Arc::new(Image {
            id: 9,
            generation: 42,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba,
            pixels: vec![1, 2, 3, 4],
            source: None,
        })];
        let keys = expected.image_keys();
        pane.shared.published.lock().unwrap().frame = Some(Arc::new(expected.clone()));
        let attached = request(
            &pane,
            json!({
                "op":"attach", "size":expected.size,
                "visible":false, "interactive":false, "input":false, "clipboard":false,
            }),
        );
        let id = attached["view_id"].as_str().unwrap();
        let poll = pane_reply(
            &pane,
            json!({
                "op":"poll", "view_id":id, "resources":keys, "row_deltas":true,
            }),
        );
        let mut actual = None;
        scene_wire::decode(poll.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut 0, &mut actual)
            .unwrap();
        assert!(actual.unwrap().images.is_empty());
        assert_eq!(poll.metadata["image_refs"], json!(keys));
        let inspect = pane_reply(&pane, json!({"op":"inspect"}));
        let mut actual = None;
        scene_wire::decode(inspect.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut 0, &mut actual)
            .unwrap();
        assert_eq!(actual.as_ref(), Some(&expected));
        let cold = Payload::Pane(inspect).into_json().unwrap();
        assert_eq!(cold["frame"], json!(expected));
        assert!(
            pane.request(
                serde_json::from_value(json!({
                    "op":"poll", "view_id":id, "resources":vec![keys[0];1025],
                }))
                .unwrap()
            )
            .is_err()
        );
        assert!(
            pane.request(
                serde_json::from_value(json!({
                    "op":"poll", "view_id":id, "scene_encoding":"unknown",
                }))
                .unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn change_wait_handles_notification_before_or_after_wait_registration() {
        let changes = Arc::new(SnapshotChanges::default());
        let after = changes.revision();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let waiter = {
            let changes = changes.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                changes.wait(after, u64::MAX);
                changes.revision()
            })
        };
        barrier.wait();
        changes.notify();
        assert_ne!(waiter.join().unwrap(), after);
        changes.wait(after, 1000);
        changes.wait(changes.revision(), 1);
    }

    #[test]
    fn clipboard_clear_and_shutdown_publish_control_changes_without_a_new_frame() {
        let pane = pane();
        let (response, result) = mpsc::sync_channel(1);
        let info = ClipboardPending {
            request_id: "request".into(),
            view_id: "view".into(),
            request: bkpr_protocol::ClipboardRequest {
                operation: bkpr_protocol::ClipboardOperation::Read {
                    mimes: Vec::new(),
                    list: false,
                },
                location: ClipboardLocation::Standard,
                name: String::new(),
                granted: false,
                can_remember: false,
                paste_offer_id: None,
            },
        };
        *pane.shared.clipboard.lock().unwrap() = Some(ClipboardWait { info, response });
        let before = pane.shared.changes.revision();
        pane.cancel_clipboard(None);
        assert_ne!(pane.shared.changes.revision(), before);
        assert!(pane.shared.clipboard.lock().unwrap().is_none());
        assert!(result.try_recv().is_ok());
        let before = pane.shared.changes.revision();
        request(&pane, json!({"op":"shutdown"}));
        assert_ne!(pane.shared.changes.revision(), before);
        assert_eq!(pane.shared.published.lock().unwrap().revision, 1);
    }
}
