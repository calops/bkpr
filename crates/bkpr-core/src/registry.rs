//! Backend-owned workspace intent, pane membership, and live execution state.
//! Reopening restores persisted metadata, not PTYs or running processes.
use crate::{Pane, SpawnSpec};
mod agents;
mod automatic;
mod capture;
mod chat;
mod ci;
mod context;
mod control;
mod directories;
pub(crate) mod display_access;
pub(crate) mod files;
mod graphical;
mod legacy_channels;
mod managed_launch;
pub(crate) use managed_launch::ManagedLaunchRefused;
pub(crate) use sessions::requires_external_user;
pub(crate) mod notification_capture;
mod project;
pub(crate) mod recovery;
pub(crate) mod sessions;
pub(crate) mod usage;
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::*;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};
use uuid::Uuid;
const STORAGE_VERSION: u32 = 5;
const FULL_REPLY: wire::ReplySupport = wire::ReplySupport {
    graphical_panes: true,
    chat_panes: true,
    authority_failure: false,
};
const MAX_RECORD: u64 = 4 * 1024 * 1024;
/// Bound on the whole registry file. Chat panes don't count toward [`MAX_RECORD`],
/// so this leaves room for one in every workspace that fits there.
const MAX_REGISTRY_FILE: u64 = 6 * MAX_RECORD;

enum ChannelProjection {
    Native,
    Agent,
}

#[derive(Debug)]
pub(crate) struct SessionClosing(pub(crate) &'static str);
impl std::fmt::Display for SessionClosing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}
impl std::error::Error for SessionClosing {}

/// A mutation conflicts with an in-progress workspace or window close.
///
/// Returned through [`anyhow::Error`] when the target is reserved for closing;
/// other busy conditions, such as an in-progress spawn, use separate errors.
#[derive(Debug)]
pub struct RegistryBusy {
    /// Workspace or window ID whose close reservation blocks the mutation.
    pub target_id: String,
}
impl std::fmt::Display for RegistryBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "target busy: close in progress ({})",
            self.target_id
        )
    }
}
impl std::error::Error for RegistryBusy {}

/// The target workspace is gone, reserved by a spawn, or at another revision.
#[derive(Debug)]
struct WorkspaceConflict(String);
impl std::fmt::Display for WorkspaceConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for WorkspaceConflict {}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    version: u32,
    registry: RegistrySnapshot,
    recoveries: BTreeMap<String, HarnessRecovery>,
    directories: BTreeMap<String, directories::Directory>,
    automatic: BTreeMap<String, HarnessRecovery>,
    // LEGACY_COMPAT(next-major): old records lack label origin; absence keeps
    // their saved labels fixed rather than guessing which names were explicit.
    #[serde(default)]
    automatic_titles: BTreeSet<String>,
    #[serde(default)]
    recovery_titles: BTreeMap<String, String>,
    #[serde(default)]
    channel_participants: BTreeMap<String, recovery::SavedParticipant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinator_checkpoint: Option<agents::CoordinatorCheckpoint>,
    #[serde(skip)]
    gui_replacements: BTreeMap<String, graphical::GuiReplacement>,
}
// Persistence is an explicit intent whitelist, not serialization of live facts.
// Borrow the record: a metadata write need not copy every foreground observation.
#[derive(Serialize)]
struct DurableRecord<'a> {
    version: u32,
    registry: DurableRegistry<'a>,
    recoveries: &'a BTreeMap<String, HarnessRecovery>,
    directories: &'a BTreeMap<String, directories::Directory>,
    automatic: &'a BTreeMap<String, HarnessRecovery>,
    automatic_titles: &'a BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    recovery_titles: &'a BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    channel_participants: &'a BTreeMap<String, recovery::SavedParticipant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinator_checkpoint: &'a Option<agents::CoordinatorCheckpoint>,
}
#[derive(Serialize)]
struct DurableRegistry<'a> {
    revision: u64,
    workspaces: graphical::DurableWorkspaces<'a>,
    panes: DurablePanes<'a>,
    #[serde(skip_serializing_if = "graphical::DurableChats::is_empty")]
    chat_panes: graphical::DurableChats<'a>,
}
struct DurablePanes<'a>(&'a [PaneInfo]);
#[derive(Serialize)]
struct DurablePane<'a> {
    id: &'a str,
    workspace_id: &'a Option<String>,
    window_id: &'a Option<String>,
    title: &'a str,
    status: PaneStatus,
    exit_code: Option<i32>,
    #[serde(with = "bkpr_protocol::path_wire")]
    cwd: &'a Path,
    #[serde(with = "bkpr_protocol::path_wire")]
    home: &'a Path,
    isolated_environment: bool,
}
impl Serialize for DurablePanes<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for pane in self.0 {
            sequence.serialize_element(&DurablePane {
                id: &pane.id,
                workspace_id: &pane.workspace_id,
                window_id: &pane.window_id,
                title: &pane.title,
                status: pane.status,
                exit_code: pane.exit_code,
                cwd: &pane.cwd,
                home: &pane.home,
                isolated_environment: pane.isolated_environment,
            })?;
        }
        sequence.end()
    }
}
struct State {
    record: Record,
    live: BTreeMap<String, Pane>,
    graphical_sources: BTreeMap<String, Arc<graphical::GraphicalSource>>,
    spawning: usize,
    #[cfg(target_os = "linux")]
    spawning_graphical: usize,
    spawn_workspaces: BTreeSet<String>,
    spawn_workspace_names: BTreeMap<String, String>,
    closing_workspaces: BTreeSet<String>,
    closing_windows: BTreeSet<String>,
    closing_panes: BTreeSet<String>,
    closing_document_panes: BTreeSet<String>,
    resuming: BTreeMap<String, recovery::ResumeAttempt>,
    pending_coordinators: BTreeMap<String, agents::CoordinatorResume>,
    bootstrap_started: bool,
    restore_batch: bool,
    pending_directories: BTreeMap<String, directories::Pending>,
    failed_restores: BTreeSet<String>,
    closing: bool,
    durability_error: Option<String>,
}
impl State {
    fn discard_coordinator_resume(&mut self, pane_id: &str) {
        if self.pending_coordinators.is_empty() {
            return;
        }
        let workspace = self
            .record
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == pane_id)
            .and_then(|pane| pane.workspace_id.as_ref());
        if let Some(workspace) = workspace
            && self
                .pending_coordinators
                .get(workspace)
                .is_some_and(|intent| intent.pane_id == pane_id)
        {
            self.pending_coordinators.remove(workspace);
        }
    }

    fn discard_coordinator_in(&mut self, workspace: &str, pane_id: &str) {
        if self
            .pending_coordinators
            .get(workspace)
            .is_some_and(|intent| intent.pane_id == pane_id)
        {
            self.pending_coordinators.remove(workspace);
        }
    }
}
const MAX_INTEGRATION_OBSERVATIONS: usize = 256;
const INTEGRATION_WORKERS: usize = 4;
const INTEGRATION_QUEUE: usize = 64;
const INTEGRATION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IntegrationKey {
    pub(super) pane_id: String,
    pub(super) kind: &'static str,
    pub(super) pid: u32,
    pub(super) birth: String,
}
pub(super) struct IntegrationObservation {
    pub(super) launch_selector: Option<String>,
    pub(super) durable: Option<bool>,
    pub(super) pending: bool,
    pub(super) resolved: bool,
    pub(super) last_used: u64,
    pub(super) started_at: Instant,
}
pub(super) struct IntegrationProbe {
    pub(super) key: IntegrationKey,
    pub(super) kind: HarnessKind,
    pub(super) pid: i32,
    pub(super) data_root: PathBuf,
    pub(super) cwd: Option<PathBuf>,
    pub(super) selector: Option<String>,
}
#[cfg(test)]
type IntegrationProbeHook = Arc<dyn Fn(&IntegrationProbe) -> Option<bool> + Send + Sync>;
struct IntegrationTask {
    probe: IntegrationProbe,
    owner: std::sync::Weak<Inner>,
    #[cfg(test)]
    hook: Option<IntegrationProbeHook>,
}
static INTEGRATION_POOL: OnceLock<Mutex<Option<crossbeam_channel::Sender<IntegrationTask>>>> =
    OnceLock::new();

#[cfg(test)]
type RowCompareHook = Arc<dyn Fn(bool) + Send + Sync>;

struct Inner {
    root: PathBuf,
    session: SessionInfo,
    spawn_defaults: std::sync::OnceLock<SpawnDefaults>,
    clients: Mutex<BTreeMap<String, Arc<sessions::ClientLease>>>,
    state: Mutex<State>,
    // Serialize durable writers, never pane I/O. Lock order: transaction, then state.
    transaction: Mutex<()>,
    captures: Mutex<crate::harness::Captures>,
    notifications: std::sync::OnceLock<crate::notifications::NotificationService>,
    standalone_attention: std::sync::OnceLock<notification_capture::ChannelAttentionWorker>,
    channels: crate::channels::ChannelEngine,
    channel_expiry: legacy_channels::Expiry,
    agents: Arc<agents::Agents>,
    roles: agents::RoleService,
    spawn_environment: Mutex<Option<crate::harness::SpawnEnvironment>>,
    ssh_agent: Mutex<Option<Arc<crate::ssh_agent::Relay>>>,
    ssh_agent_sequence: std::sync::atomic::AtomicU64,
    ssh_agent_selected: Mutex<Option<String>>,
    observer_started: std::sync::atomic::AtomicBool,
    session_end: std::sync::atomic::AtomicBool,
    session_end_waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    status_wake: crossbeam_channel::Sender<()>,
    status_events: crossbeam_channel::Receiver<()>,
    integration_observations: Mutex<BTreeMap<IntegrationKey, IntegrationObservation>>,
    integration_overflowed: std::sync::atomic::AtomicBool,
    integration_sender: Mutex<Option<crossbeam_channel::Sender<IntegrationTask>>>,
    integration_tick: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    integration_probe_hook: Arc<Mutex<Option<IntegrationProbeHook>>>,
    project_wake: crossbeam_channel::Sender<()>,
    project_cancel: Arc<std::sync::atomic::AtomicBool>,
    project_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    ci_wake: crossbeam_channel::Sender<()>,
    ci_cancel: Arc<std::sync::atomic::AtomicBool>,
    ci_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    ci_refresh: Mutex<Vec<CiRefreshTarget>>,
    agent_troubles: Mutex<Vec<notification_capture::AgentTrouble>>,
    /// Acquired after captures; nothing else is locked while holding it.
    usage_events: Mutex<usage::events::Tracker>,
    /// Orders the comparison of usage groups. Acquired before any other lock.
    usage_rows: Mutex<()>,
    /// Runs once a batch of events has passed every wait, just before it is checked again.
    #[cfg(test)]
    before_event_commit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Runs before usage groups are compared, and with true once an update was taken.
    #[cfg(test)]
    during_row_compare: Mutex<Option<RowCompareHook>>,
    ci_inputs: Mutex<BTreeMap<PathBuf, u64>>,
    ci_input_generation: std::sync::atomic::AtomicU64,
    public_handles: std::sync::atomic::AtomicUsize,
    shutdown_result: Mutex<Option<std::result::Result<(), String>>>,
    changed: Condvar,
    _lease: Lease,
    #[cfg(test)]
    spawn_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    spawn_started: Mutex<Option<SpawnStarted>>,
    #[cfg(test)]
    persist_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    capture_admission_wait: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
    #[cfg(test)]
    control_resume_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    control_observe_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    control_cleanup_barrier: Mutex<Option<Arc<SpawnBarrier>>>,
    #[cfg(test)]
    request_wait_entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.project_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.project_wake.try_send(());
        self.ci_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.ci_wake.try_send(());
        self.agents.shutdown();
        if let Some(relay) = self.ssh_agent.get_mut().unwrap().take() {
            let _ = relay.shutdown();
        }
    }
}
#[cfg(test)]
struct SpawnBarrier {
    entered: std::sync::mpsc::SyncSender<()>,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
}
#[cfg(test)]
type SpawnStarted = Arc<dyn Fn(&Pane) + Send + Sync>;
struct Lease {
    file: File,
    released: Arc<LeaseReleased>,
}
#[derive(Default)]
pub(crate) struct LeaseReleased {
    complete: Mutex<bool>,
    changed: Condvar,
}
impl LeaseReleased {
    pub(crate) fn wait(&self) {
        let complete = self.complete.lock().unwrap();
        drop(
            self.changed
                .wait_while(complete, |complete| !*complete)
                .unwrap(),
        );
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
        *self.released.complete.lock().unwrap() = true;
        self.released.changed.notify_all();
    }
}
enum SpawnTarget {
    Place {
        workspace_id: Option<String>,
        window_id: Option<String>,
        expected_revision: Option<u64>,
        layout: Option<SpawnLayoutNode>,
        support: wire::ReplySupport,
        author: chat::Author,
    },
    Reopen {
        workspace_id: String,
        window_id: String,
        expected_revision: u64,
        pane_id: String,
    },
    Restore {
        workspace_id: String,
        window_id: String,
        pane_id: String,
    },
    CreateWorkspace {
        workspace_id: String,
        window_id: String,
        name: Option<String>,
        bootstrap: bool,
    },
    CreateWindow {
        workspace_id: String,
        window_id: String,
        expected_revision: u64,
        name: Option<String>,
    },
}
impl SpawnTarget {
    fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::Place { workspace_id, .. } => workspace_id.as_deref(),
            Self::Reopen { workspace_id, .. }
            | Self::Restore { workspace_id, .. }
            | Self::CreateWorkspace { workspace_id, .. }
            | Self::CreateWindow { workspace_id, .. } => Some(workspace_id),
        }
    }
    fn window_id(&self) -> Option<&str> {
        match self {
            Self::Place { window_id, .. } => window_id.as_deref(),
            Self::Reopen { window_id, .. }
            | Self::Restore { window_id, .. }
            | Self::CreateWorkspace { window_id, .. }
            | Self::CreateWindow { window_id, .. } => Some(window_id),
        }
    }
    fn check(&self, state: &State) -> Result<()> {
        if let Some(window_id) = self.window_id() {
            window_available(state, window_id)?;
        }
        let r = &state.record.registry;
        match self {
            Self::Place {
                workspace_id,
                window_id,
                expected_revision,
                layout,
                support,
                author,
            } => {
                check_spawn_window(
                    r,
                    workspace_id.as_deref(),
                    window_id.as_deref(),
                    *expected_revision,
                )?;
                if let Some(workspace_id) = workspace_id {
                    graphical::guard_graphical_window(
                        r,
                        support.graphical_panes,
                        workspace_id,
                        window_id.as_deref(),
                    )?;
                    if let Some(window_id) = window_id {
                        chat::guard_layout(r, *support, *author, window_id, |chat| {
                            layout
                                .as_ref()
                                .is_some_and(|layout| spawn_layout_keeps(layout, chat))
                        })?;
                    }
                }
                ensure!(
                    layout.is_some() == workspace_id.is_some(),
                    "bound spawn requires a complete layout; unowned spawn requires no layout"
                );
                Ok(())
            }
            Self::Reopen {
                workspace_id,
                window_id,
                expected_revision,
                pane_id,
            } => {
                check_spawn_window(
                    r,
                    Some(workspace_id),
                    Some(window_id),
                    Some(*expected_revision),
                )?;
                let pane = r
                    .panes
                    .iter()
                    .find(|pane| &pane.id == pane_id)
                    .context("unknown pane")?;
                ensure!(
                    pane.workspace_id.as_deref() == Some(workspace_id)
                        && pane.window_id.as_deref() == Some(window_id),
                    "pane belongs to another window"
                );
                ensure!(
                    pane.status != PaneStatus::Running
                        && state.live.get(pane_id).is_none_or(|pane| pane
                            .shared
                            .finished
                            .load(std::sync::atomic::Ordering::Acquire)),
                    "cannot reopen a live pane; open a new pane instead"
                );
                let window = find_window(r, workspace_id, window_id)?;
                ensure!(
                    window
                        .layout
                        .as_ref()
                        .is_some_and(|layout| layout.contains(pane_id)),
                    "window layout does not reference pane"
                );
                Ok(())
            }
            Self::Restore {
                workspace_id,
                window_id,
                pane_id,
            } => {
                find_window(r, workspace_id, window_id)?;
                let pane = r
                    .panes
                    .iter()
                    .find(|pane| &pane.id == pane_id)
                    .context("unknown saved pane")?;
                ensure!(
                    pane.workspace_id.as_ref() == Some(workspace_id)
                        && pane.window_id.as_ref() == Some(window_id),
                    "saved pane membership changed"
                );
                ensure!(
                    pane.status != PaneStatus::Running
                        && state.live.get(pane_id).is_none_or(|pane| pane
                            .shared
                            .finished
                            .load(std::sync::atomic::Ordering::Acquire)),
                    "saved execution is still running"
                );
                Ok(())
            }
            Self::CreateWorkspace { name, .. } => {
                workspace_creation_available(state)?;
                if let Some(name) = name.as_deref().filter(|name| !name.trim().is_empty()) {
                    valid_name(name)?;
                }
                Ok(())
            }
            Self::CreateWindow {
                workspace_id,
                expected_revision,
                name,
                ..
            } => {
                let w = r
                    .workspaces
                    .iter()
                    .find(|w| &w.id == workspace_id)
                    .ok_or_else(|| WorkspaceConflict("unknown workspace".into()))?;
                ensure!(
                    w.revision == *expected_revision,
                    WorkspaceConflict(format!(
                        "stale workspace revision for {workspace_id}: current {}",
                        w.revision
                    ))
                );
                if let Some(name) = name.as_deref().filter(|name| !name.trim().is_empty()) {
                    valid_name(name)?;
                }
                Ok(())
            }
        }
    }
}
struct SpawnReservation {
    inner: Arc<Inner>,
    workspace_id: Option<String>,
    resume_pane: Option<String>,
    committed: bool,
    count: usize,
    #[cfg(target_os = "linux")]
    graphical: bool,
}
impl Drop for SpawnReservation {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        state.spawning -= self.count;
        #[cfg(target_os = "linux")]
        if self.graphical {
            state.spawning_graphical -= self.count;
        }
        if !self.committed
            && let Some(id) = &self.resume_pane
        {
            state.resuming.remove(id);
        }
        if let Some(workspace_id) = &self.workspace_id {
            state.spawn_workspaces.remove(workspace_id);
            state.spawn_workspace_names.remove(workspace_id);
        }
        self.inner.changed.notify_all();
        drop(state);
        let registry = Registry {
            inner: self.inner.clone(),
            fresh: false,
            lifecycle_owner: false,
        };
        let _ = registry.drain_completions();
    }
}
// Unpublished children never carry registry recovery authority.
struct SpawnChildren {
    panes: Vec<Pane>,
    committed: bool,
}
impl Drop for SpawnChildren {
    fn drop(&mut self) {
        if !self.committed {
            for pane in &self.panes {
                let _ = pane.request(PaneRequest::Shutdown);
            }
        }
    }
}
/// Cloneable handle to one exclusively owned state root and its live panes.
///
/// Clones share registry state, pane executions, and the state-root ownership
/// lease. Opening restores workspace and recovery metadata, not running
/// processes or terminal contents. Use [`Self::shutdown`] for coordinated
/// teardown before releasing the handles.
pub struct Registry {
    inner: Arc<Inner>,
    fresh: bool,
    lifecycle_owner: bool,
}
impl Clone for Registry {
    fn clone(&self) -> Self {
        if self.lifecycle_owner {
            self.inner
                .public_handles
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Self {
            inner: self.inner.clone(),
            fresh: self.fresh,
            lifecycle_owner: self.lifecycle_owner,
        }
    }
}
fn same_process(probe: &IntegrationProbe) -> bool {
    crate::harness_process::process(probe.pid)
        .ok()
        .flatten()
        .is_some_and(|process| process.identity == probe.key.birth)
}
fn integration_present(probe: &IntegrationProbe) -> Option<bool> {
    if !same_process(probe) {
        return None;
    }
    let environment = crate::harness_process::environment(probe.pid);
    let result = if probe.kind == HarnessKind::Omp {
        let mut environment = environment?;
        let arguments = crate::harness_process::arguments(probe.pid)?;
        if let Some(profile) =
            bkpr_protocol::integration::omp_profile_override(arguments.get(1..).unwrap_or_default())
                .ok()?
        {
            environment.insert(OsString::from("OMP_PROFILE"), profile);
        }
        let home = environment
            .get(OsStr::new("HOME"))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())?;
        let cwd = probe.cwd.as_deref()?;
        let loader = bkpr_protocol::integration::omp_agent_directory(&home, cwd, &environment)
            .ok()?
            .join("extensions/bkpr.ts");
        let data_root = bkpr_protocol::integration::integration_data_root_from_environment(
            &home,
            &environment,
        )?;
        bkpr_protocol::integration::durable_integration_present(
            &data_root,
            probe.kind,
            Some(&loader),
        )
    } else {
        let data_root = match &environment {
            Some(environment) => {
                let home = environment
                    .get(OsStr::new("HOME"))
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())?;
                bkpr_protocol::integration::integration_data_root_from_environment(
                    &home,
                    environment,
                )?
            }
            None => probe.data_root.clone(),
        };
        bkpr_protocol::integration::durable_integration_present(&data_root, probe.kind, None)
    };
    same_process(probe).then_some(result).flatten()
}

fn evict_resolved_observation(
    observations: &mut BTreeMap<IntegrationKey, IntegrationObservation>,
) -> bool {
    let victim = observations
        .iter()
        .filter(|(_, entry)| !entry.pending)
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(key, _)| key.clone());
    if let Some(victim) = victim {
        observations.remove(&victim);
        true
    } else {
        false
    }
}
fn record_integration_result(
    inner: &Inner,
    probe: &IntegrationProbe,
    result: Option<bool>,
    tick: u64,
) {
    let mut observations = inner.integration_observations.lock().unwrap();
    if let Some(entry) = observations.get_mut(&probe.key) {
        if entry.pending {
            entry.pending = false;
            entry.durable = result;
            entry.resolved = true;
            entry.last_used = tick;
        }
        return;
    }
    // A late result whose observation entry was evicted is retained so the next
    // observation can reuse it without re-probing.
    if observations.len() >= MAX_INTEGRATION_OBSERVATIONS
        && !evict_resolved_observation(&mut observations)
    {
        return;
    }
    observations.insert(
        probe.key.clone(),
        IntegrationObservation {
            launch_selector: probe.selector.clone(),
            durable: result,
            pending: false,
            resolved: true,
            last_used: tick,
            started_at: Instant::now(),
        },
    );
}
fn start_integration_workers() -> std::io::Result<crossbeam_channel::Sender<IntegrationTask>> {
    let (sender, receiver): (
        crossbeam_channel::Sender<IntegrationTask>,
        crossbeam_channel::Receiver<IntegrationTask>,
    ) = crossbeam_channel::bounded(INTEGRATION_QUEUE);
    for index in 0..INTEGRATION_WORKERS {
        let receiver = receiver.clone();
        std::thread::Builder::new()
            .name(format!("bkpr-integration-{index}"))
            .spawn(move || {
                while let Ok(task) = receiver.recv() {
                    if task.owner.upgrade().is_none() {
                        continue;
                    }
                    #[cfg(test)]
                    let result = match task.hook.clone() {
                        Some(callback) => callback(&task.probe),
                        None => integration_present(&task.probe),
                    };
                    #[cfg(not(test))]
                    let result = integration_present(&task.probe);
                    let Some(inner) = task.owner.upgrade() else {
                        continue;
                    };
                    let tick = inner
                        .integration_tick
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        .wrapping_add(1);
                    record_integration_result(&inner, &task.probe, result, tick);
                }
            })?;
    }
    Ok(sender)
}
fn integration_sender() -> Option<crossbeam_channel::Sender<IntegrationTask>> {
    let slot = INTEGRATION_POOL.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap();
    if guard.is_none() {
        *guard = start_integration_workers().ok();
    }
    guard.clone()
}

impl Drop for Registry {
    fn drop(&mut self) {
        if self.lifecycle_owner
            && self
                .inner
                .public_handles
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
                == 1
        {
            // A worker's temporary Inner reference is not an owner of the state
            // root. Join while this last public handle still retains the lease.
            self.inner.channel_expiry.stop();
            if let Some(attention) = self.inner.standalone_attention.get() {
                attention.stop();
            }
            self.stop_projects();
            self.stop_ci();
        }
    }
}

impl Registry {
    pub(crate) fn lease_released(&self) -> Arc<LeaseReleased> {
        self.inner._lease.released.clone()
    }
    pub(crate) fn session_info(&self) -> &SessionInfo {
        &self.inner.session
    }
    /// Opens the state root using [`DEFAULT_SESSION_NAME`].
    ///
    /// Has the same ownership, recovery, and error contracts as [`Self::open_named`].
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_named(root, DEFAULT_SESSION_NAME)
    }
    /// Exclusively opens a private state root and starts its background services.
    ///
    /// Creates a missing root and initial registry. Existing pane records reopen
    /// as stopped, with transient process and harness observations cleared.
    /// `name` identifies the session associated with this root.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid session name, a nonabsolute or nonprivate
    /// root, an existing owner, invalid stored metadata, or a storage or
    /// background-service startup failure.
    pub fn open_named(root: &Path, name: &str) -> Result<Self> {
        Self::open_named_in_host(root, name, &Uuid::new_v4().to_string())
    }
    /// Opens an independent session belonging to the given host incarnation.
    ///
    /// Retains [`Self::open_named`]'s storage and ownership checks, and assigns
    /// a fresh session instance even when reopening the same durable session.
    pub fn open_named_in_host(root: &Path, name: &str, daemon_id: &str) -> Result<Self> {
        ensure!(Uuid::parse_str(daemon_id).is_ok(), "invalid host identity");
        valid_session_name(name)?;
        ensure!(root.is_absolute(), "state root must be absolute");
        private_directory(root)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join("owner.lock"))?;
        check_file(&lease)?;
        ensure!(
            lease.metadata()?.nlink() == 1,
            "owner lease cannot have hard links"
        );
        lease
            .try_lock_exclusive()
            .context("state root already owned by another daemon")?;
        let lease = Lease {
            file: lease,
            released: Arc::new(LeaseReleased::default()),
        };
        let session = sessions::open_session(root, name, daemon_id)?;
        let stored = read_record(root)?;
        let fresh = stored.is_none();
        let mut record = stored.unwrap_or(Record {
            version: STORAGE_VERSION,
            recoveries: BTreeMap::new(),
            directories: BTreeMap::new(),
            automatic: BTreeMap::new(),
            automatic_titles: BTreeSet::new(),
            recovery_titles: BTreeMap::new(),
            channel_participants: BTreeMap::new(),
            coordinator_checkpoint: None,
            gui_replacements: BTreeMap::new(),
            registry: RegistrySnapshot {
                revision: 0,
                workspaces: Vec::new(),
                panes: Vec::new(),
                graphical_panes: Vec::new(),
                chat_panes: Vec::new(),
            },
        });
        validate_record(&record)?;
        let coordinator_checkpoint = record.coordinator_checkpoint.take();
        let mut stopped = false;
        for pane in &mut record.registry.panes {
            stopped |= pane.foreground_cwd.is_some()
                || pane.harness.is_some()
                || pane.harness_status.is_some()
                || pane.project.is_some();
            pane.foreground_cwd = None;
            pane.harness = None;
            pane.harness_status = None;
            pane.harness_status_changed_at_ms = None;
            pane.project = None;
            if pane.status != PaneStatus::Stopped {
                // No persisted pane has a terminal handle after daemon restart.
                // Retain a known historical exit code, but never advertise an attachable scene.
                if pane.status == PaneStatus::Running {
                    pane.exit_code = None;
                }
                pane.status = PaneStatus::Stopped;
                stopped = true;
            }
        }
        if stopped {
            record.registry.revision = next_revision(record.registry.revision)?;
        }
        if stopped || fresh || coordinator_checkpoint.is_some() {
            persist(root, &record)?;
        }
        let pending_coordinators = coordinator_checkpoint
            .filter(|checkpoint| checkpoint.session_id == session.session_id)
            .map(|checkpoint| checkpoint.assignments)
            .unwrap_or_default();
        let (status_wake, status_events) = crossbeam_channel::bounded(1);
        let (project_wake, project_events) = crossbeam_channel::bounded(1);
        let (ci_wake, ci_events) = crossbeam_channel::bounded(1);
        let agents = Arc::new(agents::Agents::new());
        let channels = crate::channels::ChannelEngine::for_session(root.to_owned(), &session);
        let legacy_expiry = legacy_channels::migrate(root, &record, &channels)?;
        if !record.registry.workspaces.is_empty() {
            channels.provision(record.registry.workspaces.iter().map(|w| w.id.as_str()));
        }
        let registry = Self {
            inner: Arc::new(Inner {
                root: root.to_owned(),
                session,
                spawn_defaults: std::sync::OnceLock::new(),
                clients: Mutex::new(BTreeMap::new()),
                state: Mutex::new(State {
                    record,
                    live: BTreeMap::new(),
                    graphical_sources: BTreeMap::new(),
                    spawning: 0,
                    #[cfg(target_os = "linux")]
                    spawning_graphical: 0,
                    spawn_workspaces: BTreeSet::new(),
                    spawn_workspace_names: BTreeMap::new(),
                    closing_workspaces: BTreeSet::new(),
                    closing_windows: BTreeSet::new(),
                    closing_panes: BTreeSet::new(),
                    closing_document_panes: BTreeSet::new(),
                    resuming: BTreeMap::new(),
                    pending_coordinators,
                    bootstrap_started: false,
                    restore_batch: false,
                    pending_directories: BTreeMap::new(),
                    failed_restores: BTreeSet::new(),
                    closing: false,
                    durability_error: None,
                }),
                transaction: Mutex::new(()),
                captures: Mutex::new(crate::harness::Captures::default()),
                notifications: std::sync::OnceLock::new(),
                standalone_attention: std::sync::OnceLock::new(),
                channels,
                channel_expiry: legacy_channels::Expiry::default(),
                agents,
                roles: agents::RoleService::default(),
                spawn_environment: Mutex::new(None),
                ssh_agent: Mutex::new(None),
                ssh_agent_sequence: std::sync::atomic::AtomicU64::new(0),
                ssh_agent_selected: Mutex::new(None),
                observer_started: std::sync::atomic::AtomicBool::new(false),
                session_end: std::sync::atomic::AtomicBool::new(false),
                session_end_waker: Mutex::new(None),
                status_wake,
                status_events,
                integration_observations: Mutex::new(BTreeMap::new()),
                integration_overflowed: std::sync::atomic::AtomicBool::new(false),
                integration_sender: Mutex::new(None),
                integration_tick: std::sync::atomic::AtomicU64::new(0),
                #[cfg(test)]
                integration_probe_hook: Arc::new(Mutex::new(None)),
                project_wake,
                project_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                project_worker: Mutex::new(None),
                ci_wake,
                ci_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                ci_worker: Mutex::new(None),
                ci_refresh: Mutex::new(Vec::new()),
                agent_troubles: Mutex::new(Vec::new()),
                usage_events: Mutex::new(usage::events::Tracker::default()),
                usage_rows: Mutex::new(()),
                #[cfg(test)]
                before_event_commit: Mutex::new(None),
                #[cfg(test)]
                during_row_compare: Mutex::new(None),
                ci_inputs: Mutex::new(BTreeMap::new()),
                ci_input_generation: std::sync::atomic::AtomicU64::new(0),
                public_handles: std::sync::atomic::AtomicUsize::new(1),
                shutdown_result: Mutex::new(None),
                changed: Condvar::new(),
                _lease: lease,
                #[cfg(test)]
                spawn_barrier: Mutex::new(None),
                #[cfg(test)]
                spawn_started: Mutex::new(None),
                #[cfg(test)]
                persist_barrier: Mutex::new(None),
                #[cfg(test)]
                capture_admission_wait: Mutex::new(None),
                #[cfg(test)]
                control_resume_barrier: Mutex::new(None),
                #[cfg(test)]
                control_observe_barrier: Mutex::new(None),
                #[cfg(test)]
                control_cleanup_barrier: Mutex::new(None),
                #[cfg(test)]
                request_wait_entered: Mutex::new(None),
            }),
            fresh,
            lifecycle_owner: true,
        };
        let owner = Arc::downgrade(&registry.inner);
        registry.inner.channels.set_launch_liveness(move |id| {
            owner.upgrade().is_some_and(|inner| {
                inner.agents.tracks_launch(id)
                    && inner
                        .captures
                        .lock()
                        .unwrap()
                        .launches
                        .get(id)
                        .is_some_and(crate::harness::Launch::channel_launch_alive)
            })
        });
        registry
            .inner
            .channel_expiry
            .start(&registry, legacy_expiry)?;
        registry.inner.roles.start(&registry)?;
        registry.start_projects(project_events)?;
        registry.start_ci(ci_events)?;
        Ok(registry)
    }
    /// Whether no persisted registry record existed when this handle was opened.
    ///
    /// This opening-time flag does not change after mutations and does not
    /// indicate whether the registry currently contains workspaces or panes.
    pub fn is_fresh(&self) -> bool {
        self.fresh
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_pause_next_spawn(
        &self,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
        *self.inner.spawn_barrier.lock().unwrap() = Some(Arc::new(SpawnBarrier {
            entered,
            resume: Mutex::new(resume_rx),
        }));
        (entered_rx, resume)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_next_request_wait(&self) -> std::sync::mpsc::Receiver<()> {
        let (entered, receiver) = std::sync::mpsc::sync_channel(1);
        *self.inner.request_wait_entered.lock().unwrap() = Some(entered);
        receiver
    }
    #[cfg(test)]
    pub(crate) fn test_notify_request_wait(&self) {
        if let Some(entered) = self.inner.request_wait_entered.lock().unwrap().take() {
            let _ = entered.try_send(());
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_wait_for_closing(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        let (state, _) = self
            .inner
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| !state.closing)
            .unwrap();
        state.closing
    }
    /// Whether removing the last workspace has requested session termination.
    ///
    /// Once set, the flag remains set. It is distinct from explicit daemon
    /// shutdown and does not itself perform teardown.
    pub fn session_end_requested(&self) -> bool {
        self.inner
            .session_end
            .load(std::sync::atomic::Ordering::Acquire)
    }
    /// Replaces the callback used to wake the owner when the session ends.
    ///
    /// Invokes the callback synchronously if termination was already requested.
    /// Notifications may repeat; the callback must tolerate repeated calls.
    pub fn set_session_end_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.session_end_waker.lock().unwrap() = Some(waker.clone());
        if self.session_end_requested() {
            waker();
        }
    }
    fn notify_session_end(&self) {
        if self.session_end_requested() {
            let waker = self.inner.session_end_waker.lock().unwrap().clone();
            if let Some(waker) = waker {
                waker();
            }
        }
    }
    pub(crate) fn request_admission(&self) -> Result<()> {
        let state = self.inner.state.lock().unwrap();
        healthy(&state)?;
        ensure!(
            !state.closing && !self.session_end_requested(),
            SessionClosing("session is shutting down")
        );
        Ok(())
    }
    pub(crate) fn request_health(&self) -> Result<()> {
        healthy(&self.inner.state.lock().unwrap())
    }
    /// Returns registry metadata with effective titles from live panes.
    ///
    /// Does not refresh process observations or include terminal contents.
    ///
    /// # Errors
    ///
    /// Returns an error if a persistence failure has made this registry require
    /// a restart.
    pub fn snapshot(&self) -> Result<RegistrySnapshot> {
        let state = self.inner.state.lock().unwrap();
        healthy(&state)?;
        Ok(registry_snapshot(&state))
    }
    #[cfg(test)]
    fn mutate(
        &self,
        edit: impl FnOnce(&mut RegistrySnapshot) -> Result<()>,
    ) -> Result<RegistrySnapshot> {
        Ok(serde_json::from_value(
            self.mutate_inner(None, None, edit)?,
        )?)
    }
    fn mutate_inner(
        &self,
        workspace_id: Option<&str>,
        control: Option<&control::ControlOrigin<'_>>,
        edit: impl FnOnce(&mut RegistrySnapshot) -> Result<()>,
    ) -> Result<Value> {
        self.mutate_record_inner(workspace_id, control, |record| edit(&mut record.registry))
    }
    fn mutate_record_inner(
        &self,
        workspace_id: Option<&str>,
        control: Option<&control::ControlOrigin<'_>>,
        edit: impl FnOnce(&mut Record) -> Result<()>,
    ) -> Result<Value> {
        self.mutate_record_if(workspace_id, control, |record| edit(record).map(|()| true))
    }
    /// Commits only when `edit` reports a change; otherwise nothing is written
    /// and no revision advances.
    fn mutate_record_if(
        &self,
        workspace_id: Option<&str>,
        control: Option<&control::ControlOrigin<'_>>,
        edit: impl FnOnce(&mut Record) -> Result<bool>,
    ) -> Result<Value> {
        self.observe_control(control)?;
        let _transaction = self.inner.transaction.lock().unwrap();
        self.authorize_control(control)?;
        let mut next = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(!state.closing, SessionClosing("daemon is shutting down"));
            ensure!(
                !self.session_end_requested(),
                SessionClosing("session has ended")
            );
            if let Some(workspace_id) = workspace_id {
                workspace_available(&state, workspace_id)?;
            }
            state.record.clone()
        };
        let changed = edit(&mut next)?;
        {
            let state = self.inner.state.lock().unwrap();
            if !changed {
                return Ok(serde_json::to_value(response_snapshot(&state, control))?);
            }
            // Workspace-level metadata can advance independently, but a reserved
            // window's layout/revision/membership cannot change under its close.
            for workspace in &state.record.registry.workspaces {
                for window in &workspace.windows {
                    if state.closing_windows.contains(&window.id) {
                        let unchanged = next
                            .registry
                            .workspaces
                            .iter()
                            .flat_map(|workspace| &workspace.windows)
                            .any(|next| next.id == window.id && next.revision == window.revision);
                        ensure!(
                            unchanged,
                            RegistryBusy {
                                target_id: window.id.clone()
                            }
                        );
                    }
                }
            }
        }
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        commit_projected(
            &self.inner,
            next,
            |_| {},
            |state| response_snapshot(state, control),
        )
    }
    /// Publishes validated startup spawn defaults once, without changing the
    /// process environment or writing the defaults to disk.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid or excessive arguments, nonabsolute or
    /// NUL-containing paths, or defaults that have already been configured.
    pub fn configure_spawn_defaults(&self, defaults: SpawnDefaults) -> Result<()> {
        validate_spawn_defaults(&defaults)?;
        self.inner
            .spawn_defaults
            .set(defaults)
            .map_err(|_| anyhow::anyhow!("spawn defaults already configured"))
    }
    /// Dispatches a native protocol request without an authenticated client or
    /// harness origin.
    ///
    /// This is a trusted backend entry point, not a transport authentication
    /// boundary. Attachment registration, automatic pane context, and harness
    /// capture or agent operations require their authenticated transport paths.
    /// Pane operations still enforce the requested view's authority.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported protocol version, an operation that
    /// requires authenticated transport, or an operation-specific validation,
    /// revision, authority, lifecycle, process, or persistence failure.
    /// Close conflicts may carry [`RegistryBusy`]. A failed lifecycle operation
    /// may already have changed executions; an error does not imply rollback.
    pub fn request(&self, request: Request) -> Result<Payload> {
        self.request_native(request, FULL_REPLY, || Ok(()))
    }
    /// Serve an unregistered caller. `admit` proves it may act for the user on
    /// the workspace chat, and runs only when the request affects one.
    pub(crate) fn request_native(
        &self,
        request: Request,
        support: wire::ReplySupport,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<Payload> {
        let author = self.chat_author(&request.operation, admit)?;
        self.request_for_client(request, None, support, author)
    }
    pub(crate) fn request_channels(
        &self,
        request: bkpr_protocol::channels::ChannelRequest,
        connected: &impl Fn() -> bool,
    ) -> Result<Payload> {
        self.request_channels_for(request, None, connected, ChannelProjection::Native)
    }

    // Agent callers must first pass OS capture and native binding admission.
    fn request_channels_for(
        &self,
        mut request: bkpr_protocol::channels::ChannelRequest,
        caller: Option<&crate::harness::Launch>,
        connected: &dyn Fn() -> bool,
        projection: ChannelProjection,
    ) -> Result<Payload> {
        use crate::channels::CatalogRead;
        use bkpr_protocol::channels::ChannelRequest;
        ensure!(
            !matches!(
                request,
                ChannelRequest::BeginFile { .. }
                    | ChannelRequest::FileStatus { .. }
                    | ChannelRequest::ReadFile { .. }
            ),
            "file transfers require a direct authenticated transport opener"
        );
        let catalog = match &request {
            ChannelRequest::CatalogSnapshot { after, limit } => {
                Some((CatalogRead::Snapshot(after.as_ref()), *limit, 0))
            }
            ChannelRequest::CatalogSubscribe {
                after,
                limit,
                wait_ms,
            } => Some((CatalogRead::Changes(after), *limit, *wait_ms)),
            _ => None,
        };
        if let Some((read, limit, wait_ms)) = catalog {
            ensure!(caller.is_none(), "channel catalog requires user authority");
            request.validate()?;
            let page = self.inner.channels.catalog_request(
                read,
                &self.inner.session.session_id,
                limit,
                wait_ms,
                || {
                    let state = self.inner.state.lock().unwrap();
                    healthy(&state)?;
                    Ok(state
                        .record
                        .registry
                        .workspaces
                        .iter()
                        .map(|w| w.id.clone())
                        .collect())
                },
                || !connected() || self.session_end_requested(),
            )?;
            self.request_health()?;
            return Ok(Payload::Channels(page));
        }

        if matches!(request, ChannelRequest::ListArchivedWorkspaces { .. }) {
            ensure!(caller.is_none(), "channel archives require user authority");
        }
        let workspace = caller
            .map(|launch| self.channel_caller_workspace(launch))
            .transpose()?;
        if let Some(workspace) = &workspace {
            match &mut request {
                ChannelRequest::List { workspace_id, .. }
                | ChannelRequest::Create { workspace_id, .. } => {
                    // Workspace authority comes only from the verified launch, never this field.
                    workspace_id.clone_from(workspace);
                }
                _ => {}
            }
        }

        let with_roster = match &request {
            ChannelRequest::ListMembers { .. }
            | ChannelRequest::UserRoster { .. }
            | ChannelRequest::Post { .. }
            | ChannelRequest::PostUser { .. }
            | ChannelRequest::PostUserWithCoordinator { .. } => true,
            ChannelRequest::Create { members, .. }
            | ChannelRequest::SetMembership { members, .. } => !members.is_empty(),
            _ => false,
        };
        let admit = |workspace_id: &str, roster: crate::channels::RosterScope<'_>| {
            ensure!(
                workspace.as_deref().is_none_or(|own| own == workspace_id),
                crate::channels::ChannelAccessLost
            );
            self.channel_authority_projected(workspace_id, caller, with_roster, roster, connected)
        };
        let workspace_open = |id: &str| workspace_exists(&self.inner.state.lock().unwrap(), id);
        let cancelled = || !connected() || self.session_end_requested();
        let exact_mentions = caller
            .filter(|_| matches!(projection, ChannelProjection::Agent))
            .map(|launch| (launch.grant.launch_id.as_str(), launch.binding_generation));
        let roster_mutation = matches!(
            &request,
            ChannelRequest::SetMembership { .. } | ChannelRequest::InviteUser { .. }
        );
        if let Some(caller) = exact_mentions
            && matches!(request, ChannelRequest::ListMembers { .. })
        {
            request.validate()?;
            return self
                .inner
                .channels
                .with_delivery_store(&cancelled, &workspace_open, |store| {
                    store.compact_members(request, &admit, caller, workspace.as_deref())
                })
                .map(Payload::Control);
        }
        if matches!(projection, ChannelProjection::Agent)
            && matches!(request, ChannelRequest::History { .. })
        {
            request.validate()?;
            return self
                .inner
                .channels
                .with_delivery_store(&cancelled, &workspace_open, |store| {
                    store.compact_history(
                        request,
                        &|id| admit(id, crate::channels::RosterScope::Workspace),
                        workspace.as_deref(),
                    )
                })
                .map(Payload::Control);
        }

        let ack_caller = match &request {
            ChannelRequest::Post { post, .. } if post.acknowledge_reply => caller,
            _ => None,
        };
        let invited = match &request {
            ChannelRequest::InviteUser { channel_id, target } => {
                Some((channel_id.clone(), target.clone(), Instant::now()))
            }
            _ => None,
        };
        let (response, changed) = self.inner.channels.request_routed(
            request,
            admit,
            workspace_open,
            cancelled,
            crate::channels::ChannelRoutes {
                workspace: workspace.as_deref(),
                exact_mentions,
                publish: &|targets| self.inner.agents.publish_channel_work(targets),
                binding_live: &|launch, binding| self.channel_binding_live(launch, binding),
                direct_peer: &|participant| match caller {
                    Some(launch) => self.channel_direct_peer(launch, participant, connected),
                    None => Ok(None),
                },
                fence_user_mentions: &|workspace, bindings| {
                    let guard = self.fence_channel_bindings(workspace, bindings, ack_caller)?;
                    ensure!(connected(), crate::channels::ChannelAccessLost);
                    Ok(guard)
                },
            },
        )?;
        if changed && roster_mutation {
            self.role_roster_changed();
        }
        if let Some((channel_id, target, sent)) = invited {
            self.settle_join_request(&channel_id, &target, sent);
        }
        Ok(Payload::Channels(response))
    }

    fn request_for_client(
        &self,
        request: Request,
        client: Option<Arc<sessions::ClientLease>>,
        support: wire::ReplySupport,
        author: chat::Author,
    ) -> Result<Payload> {
        let mut result = self.request_for_origin(request, client, None, support, author)?;
        if let Payload::Control(value) = &mut result {
            graphical::project_legacy_result(value, support);
        }
        Ok(result)
    }
    fn request_for_origin(
        &self,
        request: Request,
        client: Option<Arc<sessions::ClientLease>>,
        control: Option<&control::ControlOrigin<'_>>,
        support: wire::ReplySupport,
        author: chat::Author,
    ) -> Result<Payload> {
        ensure!(
            request.version == PROTOCOL_VERSION,
            "unsupported protocol version"
        );
        if let Some(client) = &client
            && !matches!(&request.operation, Operation::SessionInfo)
        {
            client.ensure_active()?;
        }
        if matches!(
            &request.operation,
            Operation::ControlInspect { .. } | Operation::ControlPaneRead { .. }
        ) {
            bkpr_protocol::control::validate_native(&request.operation)?;
        }
        match request.operation {
            Operation::Usage { after, wait_ms, curated } => {
                ensure!(control.is_none(), "usage observations require user authority");
                return self.request_usage(after, wait_ms, curated, &|| client.as_ref().is_none_or(|c| c.is_active()));
            }
            Operation::Notifications { request } => {
                return self.request_notifications(request, &|| {
                    client.as_ref().is_none_or(|client| client.is_active())
                });
            }
            Operation::Channels { request } => {
                ensure!(control.is_none(), "channel operations require user authority");
                return self.request_channels(request, &|| {
                    client.as_ref().is_none_or(|client| client.is_active())
                });
            }
            Operation::SessionInfo => Ok(json!({
                "session": self.inner.session,
                "spawn_defaults": self.inner.spawn_defaults.get(),
                "supports_graphical_panes": true,
                "supports_chat_panes": true,
                "supports_managed_harnesses": true,
            })),
            Operation::DaemonInfo | Operation::SessionOpen { .. } | Operation::DaemonShutdown { .. } => {
                bail!("host operations require the host control endpoint")
            }
            Operation::ClientRegister { .. }
            | Operation::Client { .. }
            | Operation::ClientActivate { .. }
            | Operation::Roles { .. }
            | Operation::Display { .. }
            | Operation::ClientDetach => {
                bail!("client operations require authenticated attachment transport")
            }
            Operation::Inspect => Ok(json!({"registry":self.snapshot()?})),
            Operation::ControlInspect { query } => {
                self.control_inspect(&query, control, support)
            }
            Operation::ControlPaneRead { pane_id, query } => {
                let pane = {
                    let state = self.inner.state.lock().unwrap();
                    healthy(&state)?;
                    state.live.get(&pane_id).cloned()
                        .with_context(|| terminal_unavailable(&state, &pane_id))?
                };
                return self.control_pane_read(&pane, &query, control, client);
            }
            Operation::CiRefresh { target } => {
                self.observe_control(control)?;
                let _transaction = self.inner.transaction.lock().unwrap();
                self.authorize_control(control)?;
                Ok(json!({"registry":self.refresh_ci(&target)?}))
            }
            Operation::Context {
                pane_id: Some(pane_id),
            } => self.pane_context(&pane_id),
            Operation::Context { pane_id: None } => {
                bail!("automatic pane context requires OS-authenticated transport")
            }
            Operation::PaneGuiLaunch { .. } => bail!("bkpr launch requires an OS-authenticated foreground pane"),
            Operation::RecoveryList => self.recovery_list(),
            Operation::PaneResume { pane_id, expected } => self.resume(&pane_id, expected),
            Operation::HarnessBegin { .. }
            | Operation::HarnessEvent { .. }
            | Operation::HarnessUsage { .. }
            | Operation::HarnessContext { .. }
            | Operation::Agent { .. } => {
                bail!("capture operations require OS-authenticated transport")
            }
            Operation::Wait { after, wait_ms } => {
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                ensure!(
                    after <= state.record.registry.revision,
                    "future registry revision"
                );
                #[cfg(test)]
                self.test_notify_request_wait();
                let (state, _) = self
                    .inner
                    .changed
                    .wait_timeout_while(state, Duration::from_millis(wait_ms.min(1000)), |s| {
                        s.record.registry.revision == after
                            && !s.closing
                            && s.durability_error.is_none()
                    })
                    .unwrap();
                healthy(&state)?;
                let gui_selection = client.as_ref()
                    .filter(|client| support.graphical_panes && client.is_active())
                    .and_then(|client| client.gui_selection.lock().unwrap().as_ref()
                        .filter(|selection| selection.revision > after).cloned());
                Ok(serde_json::to_value(RegistryUpdate {
                    registry: registry_snapshot(&state),
                    gui_selection,
                })?)
            }
            Operation::WorkspaceCreate { name, initial } => {
                let id = Uuid::new_v4().to_string();
                if let Some(spec) = initial {
                    return self.spawn_control(
                        SpawnTarget::CreateWorkspace {
                            workspace_id: id,
                            window_id: Uuid::new_v4().to_string(),
                            name,
                            bootstrap: false,
                        },
                        spec,
                        control,
                    ).map(Payload::Control);
                }
                let registry = self.mutate_inner(None, control, |r| {
                    let state = self.inner.state.lock().unwrap();
                    workspace_creation_available(&state)?;
                    let name = available_name(
                        name.as_deref(),
                        "Workspace",
                        r.workspaces
                            .iter()
                            .map(|w| w.name.as_str())
                            .chain(state.spawn_workspace_names.values().map(String::as_str)),
                    )?;
                    drop(state);
                    r.workspaces.push(Workspace {
                        id: id.clone(),
                        name,
                        revision: 1,
                        windows: Vec::new(),
                    });
                    chat::provision(r, &id)
                })?;
                self.inner.channels.provision([id.as_str()]);
                Ok(json!({"registry":registry,"workspace_id":id}))
            }
            Operation::WorkspaceRename {
                workspace_id,
                expected_revision,
                name,
            } => {
                valid_name(&name)?;
                let registry = self.mutate_inner(Some(&workspace_id), control, |r| {
                    let w = workspace(r, &workspace_id, expected_revision)?;
                    w.name = name;
                    w.revision = next_revision(w.revision)?;
                    Ok(())
                })?;
                Ok(json!({"registry":registry}))
            }
            Operation::WorkspaceClose {
                workspace_id,
                expected_revision,
            } => self.close_documents(&workspace_id, None, expected_revision, control, support, author),
            Operation::WindowCreate {
                workspace_id,
                expected_revision,
                name,
                spec,
            } => self.spawn_control(
                SpawnTarget::CreateWindow {
                    workspace_id,
                    window_id: Uuid::new_v4().to_string(),
                    expected_revision,
                    name,
                },
                spec,
                control,
            ),
            Operation::WindowRename {
                workspace_id,
                window_id,
                expected_revision,
                name,
            } => {
                valid_name(&name)?;
                let registry = self.mutate_inner(Some(&workspace_id), control, |r| {
                    let w = r
                        .workspaces
                        .iter_mut()
                        .find(|w| w.id == workspace_id)
                        .context("unknown workspace")?;
                    let window = window(w, &window_id, expected_revision)?;
                    window.name = name;
                    window.revision = next_revision(window.revision)?;
                    w.revision = next_revision(w.revision)?;
                    Ok(())
                })?;
                Ok(json!({"registry":registry}))
            }
            Operation::WindowClose {
                workspace_id,
                window_id,
                expected_revision,
            } => self.close_documents(&workspace_id, Some(&window_id), expected_revision, control, support, author),
            Operation::LayoutUpdate {
                workspace_id,
                window_id,
                expected_revision,
                layout,
            } => {
                let registry = self.mutate_inner(Some(&workspace_id), control, |r| {
                    graphical::guard_graphical_window(r, support.graphical_panes, &workspace_id, Some(&window_id))?;
                    chat::guard_layout(r, support, author, &window_id, |chat| {
                        layout.as_ref().is_some_and(|layout| layout.contains(chat))
                    })?;
                    let w = r
                        .workspaces
                        .iter_mut()
                        .find(|w| w.id == workspace_id)
                        .context("unknown workspace")?;
                    let window = window(w, &window_id, expected_revision)?;
                    window.layout = layout;
                    window.revision = next_revision(window.revision)?;
                    w.revision = next_revision(w.revision)?;
                    Ok(())
                })?;
                Ok(json!({"registry":registry}))
            }
            Operation::ManagedHarnesses => {
                ensure!(control.is_none(), "the managed harness catalog requires user authority");
                self.managed_harnesses()
            }
            Operation::ManagedWindowCreate {
                workspace_id,
                expected_revision,
                kind,
                size,
            } => {
                ensure!(control.is_none(), "managed harness launch requires user authority");
                self.launch_managed_window(workspace_id, expected_revision, kind, size)
            }
            Operation::ChatOpen { workspace_id, placement } => {
                ensure!(support.chat_panes, "this operation requires a chat-pane-capable user client");
                self.open_chat(&workspace_id, placement, author)
            }
            Operation::GraphicalAttach { spec } => {
                ensure!(control.is_none(), "graphical registration requires user authority");
                graphical::require_graphical_support(support.graphical_panes)?;
                self.attach_external_graphical(spec, client.as_deref())
            }
            Operation::GraphicalLaunch { spec } => {
                graphical::require_graphical_support(support.graphical_panes)?;
                #[cfg(target_os = "linux")]
                {
                    self.launch_managed_graphical(spec, client.as_deref(), control)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = spec;
                    bail!("managed Xvnc displays require a Linux host");
                }
            }
            Operation::PaneSpawn {
                workspace_id,
                window_id,
                expected_revision,
                panes,
                layout,
            } => self.spawn_batch(
                SpawnTarget::Place {
                    workspace_id,
                    window_id,
                    expected_revision,
                    layout,
                    support,
                    author,
                },
                panes,
                None,
                None,
                true,
                control,
                &mut false,
            ),
            Operation::PaneReopen {
                workspace_id,
                window_id,
                expected_revision,
                pane_id,
                spec,
            } => self.spawn_control(
                SpawnTarget::Reopen {
                    workspace_id,
                    window_id,
                    expected_revision,
                    pane_id,
                },
                spec,
                control,
            ),
            Operation::PaneForget { pane_id } => self.forget(&pane_id, control),
            Operation::PaneRename { pane_id, title } => {
                valid_name(&title)?;
                let workspace_id = self
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .record
                    .registry
                    .panes
                    .iter()
                    .find(|p| p.id == pane_id)
                    .context("unknown pane")?
                    .workspace_id
                    .clone();
                let registry = self.mutate_record_inner(workspace_id.as_deref(), control, |record| {
                    record.automatic_titles.remove(&pane_id);
                    record.recovery_titles.remove(&pane_id);
                    let r = &mut record.registry;
                    let pane = r
                        .panes
                        .iter_mut()
                        .find(|p| p.id == pane_id)
                        .context("unknown pane")?;
                    pane.title = title;
                    if let (Some(workspace_id), Some(window_id)) =
                        (&pane.workspace_id, &pane.window_id)
                    {
                        let w = r
                            .workspaces
                            .iter_mut()
                            .find(|w| &w.id == workspace_id)
                            .context("unknown workspace")?;
                        let window = w
                            .windows
                            .iter_mut()
                            .find(|w| &w.id == window_id)
                            .context("unknown window")?;
                        window.revision = next_revision(window.revision)?;
                        w.revision = next_revision(w.revision)?;
                    }
                    Ok(())
                })?;
                self.role_roster_changed();
                Ok(json!({"registry":registry}))
            }
            Operation::PaneTerminate { pane_id } => {
                if control.is_none() {
                    if let Some(result) = self.close_graphical(&pane_id, support)? {
                        return Ok(Payload::Control(result));
                    }
                    if let Some(result) = self.close_chat(&pane_id, support, author)? {
                        return Ok(Payload::Control(result));
                    }
                }
                self.observe_control(control)?;
                {
                    let _transaction = self.inner.transaction.lock().unwrap();
                    self.authorize_control(control)?;
                }
                let (pane, workspace_id, window_id) = {
                    let state = self.inner.state.lock().unwrap();
                    healthy(&state)?;
                    let info = state.record.registry.panes.iter().find(|pane| pane.id == pane_id).context("unknown pane")?;
                    let pane = state.live.get(&pane_id).cloned().context("pane execution unavailable; reopen it or explicitly close its window/workspace")?;
                    (pane, info.workspace_id.clone(), info.window_id.clone())
                };
                pane.terminate_unattached()?;
                self.record_completion(&pane_id)?;
                let state = self.inner.state.lock().unwrap();
                Ok(json!({
                    "registry":response_snapshot_target(&state, control, workspace_id.as_deref().map(|id| (id, window_id.as_deref()))),
                    "pane_id":pane_id,"workspace_id":workspace_id,"window_id":window_id,
                }))
            }
            Operation::Pane { pane_id, request } => {
                ensure!(
                    !matches!(request, PaneRequest::Shutdown),
                    "use pane_terminate for lifecycle control"
                );
                let pane = {
                    let state = self.inner.state.lock().unwrap();
                    healthy(&state)?;
                    state
                        .live
                        .get(&pane_id)
                        .cloned()
                        .with_context(|| terminal_unavailable(&state, &pane_id))?
                };
                if matches!(&request, PaneRequest::Attach { .. } | PaneRequest::AttachDeferred { .. })
                    && pane
                        .shared
                        .finished
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    // Completed workers no longer expire leases on a timer.
                    // Reclaim this pane's stale authority before attaching a new view.
                    let expired = pane
                        .shared
                        .authority
                        .lock()
                        .unwrap()
                        .expire(std::time::Instant::now());
                    if !expired.is_empty() {
                        {
                            let mut baselines = pane.shared.delta_frames.lock().unwrap();
                            for id in expired {
                                baselines.remove(&id);
                            }
                        }
                        pane.shared.changes.notify();
                    }
                }
                let headless = match &request {
                    PaneRequest::Poll { view_id, .. } | PaneRequest::Input { view_id, .. }
                    | PaneRequest::Paste { view_id, .. } | PaneRequest::Key { view_id, .. } => view_id.is_empty(),
                    PaneRequest::Inspect => control.is_some(),
                    _ => false,
                };
                if headless {
                    return self.control_pane_request(&pane, request, control, client);
                }
                let terminating = matches!(request, PaneRequest::Terminate { .. });
                let inspection = matches!(
                    request,
                    PaneRequest::Inspect
                        | PaneRequest::Poll { .. }
                        | PaneRequest::Select { .. }
                        | PaneRequest::CopySelection { .. }
                        | PaneRequest::Search { .. }
                );
                let result = pane.request_for_client(request, client.clone())?;
                if inspection && let Some(client) = &client {
                    client.ensure_active()?;
                }
                if terminating {
                    self.record_completion(&pane_id)?;
                }
                return Ok(result);
            }
            Operation::Shutdown => {
                self.shutdown_preserving_coordinators()?;
                Ok(json!({"shutdown":true}))
            }
        }.map(Payload::Control)
    }
    fn spawn(&self, target: SpawnTarget, spec: PaneSpawnSpec) -> Result<Value> {
        self.spawn_inner(target, spec, None, None)
    }
    fn spawn_control(
        &self,
        target: SpawnTarget,
        spec: PaneSpawnSpec,
        control: Option<&control::ControlOrigin<'_>>,
    ) -> Result<Value> {
        self.spawn_batch(
            target,
            vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec,
            }],
            None,
            None,
            false,
            control,
            &mut false,
        )
    }
    fn spawn_inner(
        &self,
        target: SpawnTarget,
        spec: PaneSpawnSpec,
        resume: Option<recovery::ResumeAttempt>,
        origin: Option<(&crate::harness::Launch, &crate::harness::Peer)>,
    ) -> Result<Value> {
        self.spawn_batch(
            target,
            vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec,
            }],
            resume,
            origin,
            false,
            None,
            &mut false,
        )
    }
    // `started` becomes true before the first exec attempt; earlier errors ran nothing.
    #[allow(clippy::too_many_arguments)]
    fn spawn_batch(
        &self,
        mut target: SpawnTarget,
        entries: Vec<PaneSpawnEntry>,
        resume: Option<recovery::ResumeAttempt>,
        origin: Option<(&crate::harness::Launch, &crate::harness::Peer)>,
        report_created: bool,
        control: Option<&control::ControlOrigin<'_>>,
        started: &mut bool,
    ) -> Result<Value> {
        ensure!(!entries.is_empty(), "invalid pane batch size");
        ensure!(
            matches!(target, SpawnTarget::Place { .. }) || entries.len() == 1,
            "internal spawn requires one pane"
        );
        let count = entries.len();
        let automatic_titles: Vec<bool> = entries
            .iter()
            .map(|entry| entry.spec.title.is_none())
            .collect();
        let workspace_id = target.workspace_id().map(str::to_owned);
        let mut created_panes = BTreeMap::new();
        let mut infos = Vec::with_capacity(count);
        for entry in &entries {
            ensure!(
                !entry.reference.is_empty() && entry.reference.len() <= 256,
                "invalid pane reference"
            );
            let title = validate_spawn_spec(&entry.spec)?;
            let id = match &target {
                SpawnTarget::Restore { pane_id, .. } => pane_id.clone(),
                _ => Uuid::new_v4().to_string(),
            };
            ensure!(
                created_panes
                    .insert(entry.reference.clone(), id.clone())
                    .is_none(),
                "duplicate pane reference"
            );
            infos.push(PaneInfo {
                id,
                workspace_id: workspace_id.clone(),
                window_id: target.window_id().map(str::to_owned),
                title,
                status: PaneStatus::Running,
                exit_code: None,
                cwd: entry.spec.cwd.clone(),
                home: entry.spec.home.clone(),
                foreground_cwd: None,
                harness: None,
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: Some(project::loading(&entry.spec.cwd)),
                isolated_environment: entry.spec.isolated_environment,
            });
        }
        let id = infos[0].id.clone();
        if let Some((launch, peer)) = origin {
            crate::harness::validate_callback(peer, launch)?;
        }
        self.observe_control(control)?;
        let (workspace, candidate, layout) = {
            let _transaction = self.inner.transaction.lock().unwrap();
            self.authorize_control(control)?;
            if let Some((launch, _)) = origin {
                self.authorize_resume_origin(launch)?;
            }
            let mut state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(!state.closing, SessionClosing("daemon is shutting down"));
            ensure!(
                !self.session_end_requested(),
                SessionClosing("session has ended")
            );
            if matches!(
                target,
                SpawnTarget::CreateWorkspace {
                    bootstrap: true,
                    ..
                }
            ) && state.record.registry.panes.iter().any(|pane| {
                pane.status == PaneStatus::Running
                    && state.live.get(&pane.id).is_some_and(|pane| {
                        !pane
                            .shared
                            .finished
                            .load(std::sync::atomic::Ordering::Acquire)
                    })
            }) {
                return Ok(json!({"registry":response_snapshot(&state, control)}));
            }
            target.check(&state)?;
            let layout = match &target {
                SpawnTarget::Place {
                    layout: Some(layout),
                    ..
                } => Some(resolve_spawn_layout(
                    layout,
                    &created_panes,
                    &state.record.registry,
                )?),
                _ => None,
            };
            if let Some(resume) = &resume {
                recovery::check_resume(&state, &self.inner.captures.lock().unwrap(), resume)?;
            }
            if let Some(workspace_id) = &workspace_id {
                workspace_available(&state, workspace_id)?;
            }
            // Resolve automatic labels once, including in-flight workspaces.
            // Only this short reservation transaction owns name allocation.
            let pending_name = if let SpawnTarget::CreateWorkspace {
                name, bootstrap, ..
            } = &mut target
            {
                let resolved = available_name(
                    name.as_deref(),
                    if *bootstrap { "Main" } else { "Workspace" },
                    state
                        .record
                        .registry
                        .workspaces
                        .iter()
                        .map(|w| w.name.as_str())
                        .chain(state.spawn_workspace_names.values().map(String::as_str)),
                )?;
                *name = Some(resolved.clone());
                Some(resolved)
            } else {
                None
            };
            let workspace = workspace_id
                .as_ref()
                .map(|id| -> Result<_> {
                    let name = match &pending_name {
                        Some(name) => name.clone(),
                        None => state
                            .record
                            .registry
                            .workspaces
                            .iter()
                            .find(|w| &w.id == id)
                            .context("unknown workspace")?
                            .name
                            .clone(),
                    };
                    Ok((id.clone(), name))
                })
                .transpose()?;
            // Validate the exact layout and revisions before argv can execute.
            let candidate = spawn_record(
                state.record.clone(),
                &infos,
                &automatic_titles,
                &target,
                layout.as_ref(),
                resume.as_ref(),
            )?;
            if let Some(workspace_id) = &workspace_id {
                state.spawn_workspaces.insert(workspace_id.clone());
                if let Some(name) = pending_name {
                    state
                        .spawn_workspace_names
                        .insert(workspace_id.clone(), name);
                }
            }
            if let Some(resume) = &resume {
                state.resuming.insert(id.clone(), resume.clone());
            }
            state.spawning += count;
            (workspace, candidate, layout)
        };
        let mut reservation = SpawnReservation {
            inner: self.inner.clone(),
            workspace_id: workspace_id.clone(),
            resume_pane: resume.as_ref().map(|_| id.clone()),
            committed: false,
            count,
            #[cfg(target_os = "linux")]
            graphical: false,
        };
        // Size validation uses a bounded sink, outside registry and writer locks.
        check_record_size(&candidate)?;
        drop(candidate);
        #[cfg(test)]
        {
            let barrier = self.inner.spawn_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                barrier
                    .entered
                    .send(())
                    .context("spawn test barrier receiver closed")?;
                barrier
                    .resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .context("spawn test barrier was not released")?;
            }
        }
        self.start_observer()?;
        let environment = self.inner.spawn_environment.lock().unwrap().clone();
        let ssh_agent_socket = self
            .inner
            .ssh_agent
            .lock()
            .unwrap()
            .as_ref()
            .map(|relay| relay.socket().to_owned());
        // Rollback owns only unpublished handles: no recovery callbacks are installed
        // until durable publication. Its shutdown/reaping runs outside registry locks.
        let mut children = SpawnChildren {
            panes: Vec::with_capacity(count),
            committed: false,
        };
        // Prepare every HOME/CWD before the first exec. Isolated setup may create
        // directories, but a later invalid filesystem prerequisite cannot run an
        // earlier command. Filesystem races after this phase remain startup errors.
        let prepared = entries
            .into_iter()
            .map(|entry| {
                let spec = entry.spec;
                crate::PreparedSpawnSpec::new(SpawnSpec {
                    argv: spec.argv,
                    home: spec.home,
                    cwd: spec.cwd,
                    size: spec.size,
                    isolated_process: false,
                    isolated_environment: spec.isolated_environment,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        for (spec, info) in prepared.into_iter().zip(&infos) {
            self.observe_control(control)?;
            if control.is_some() {
                let _transaction = self.inner.transaction.lock().unwrap();
                self.authorize_control(control)?;
            }
            *started = true;
            let pane = Pane::spawn_with_id(
                spec,
                info.id.clone(),
                environment.clone(),
                Some(self.inner.status_wake.clone()),
                Some(crate::SpawnContext {
                    session: (
                        self.inner.session.session_id.clone(),
                        self.inner.session.name.clone(),
                    ),
                    workspace: workspace.clone(),
                }),
                ssh_agent_socket.clone(),
            )?;
            self.install_notification_capture(&pane);
            children.panes.push(pane);
            #[cfg(test)]
            {
                let hook = self.inner.spawn_started.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook(children.panes.last().unwrap());
                }
            }
        }
        let result = (|| -> Result<Value> {
            self.observe_control(control)?;
            let _transaction = self.inner.transaction.lock().unwrap();
            self.authorize_control(control)?;
            let current = {
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                ensure!(!state.closing, SessionClosing("daemon is shutting down"));
                ensure!(
                    !self.session_end_requested(),
                    SessionClosing("session has ended")
                );
                target.check(&state)?;
                if let Some(resume) = &resume {
                    recovery::check_resume_reserved(&state, resume, &id)?;
                }
                state.record.clone()
            };
            // Rebuild against current metadata, merging unrelated workspace commits.
            let next = spawn_record(
                current,
                &infos,
                &automatic_titles,
                &target,
                layout.as_ref(),
                resume.as_ref(),
            )?;
            commit_projected(
                &self.inner,
                next,
                |state| {
                    for (info, pane) in infos.iter().zip(&children.panes) {
                        self.install_spawn_callbacks(&info.id, pane);
                        state.live.insert(info.id.clone(), pane.clone());
                    }
                },
                |state| {
                    response_snapshot_target(
                        state,
                        control,
                        target.workspace_id().map(|id| (id, target.window_id())),
                    )
                },
            )
        })();
        let registry = result?;
        children.committed = true;
        reservation.committed = true;
        // A process can exit before callbacks are attached. Process every such
        // completion while the batch reservation still protects final membership.
        for (info, pane) in infos.iter().zip(&children.panes) {
            if pane
                .shared
                .finished
                .load(std::sync::atomic::Ordering::Acquire)
            {
                self.record_completion(&info.id)?;
            }
        }
        drop(reservation);
        if let SpawnTarget::CreateWorkspace { workspace_id, .. } = &target {
            self.inner.channels.provision([workspace_id.as_str()]);
        }
        let registry = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            if Some(state.record.registry.revision) == registry["revision"].as_u64() {
                registry
            } else {
                response_snapshot_target(
                    &state,
                    control,
                    target.workspace_id().map(|id| (id, target.window_id())),
                )
            }
        };
        let mut result = json!({
            "registry": registry,
            "pane_id": if count == 1 { Some(id) } else { None },
            "workspace_id": workspace_id,
            "window_id": target.window_id(),
        });
        if report_created {
            result["created_panes"] = json!(created_panes);
        }
        Ok(result)
    }
    fn install_spawn_callbacks(&self, id: &str, pane: &Pane) {
        self.install_recovery_title_capture(pane);
        let weak = Arc::downgrade(&self.inner);
        let terminating_id = id.to_owned();
        *pane.shared.before_terminate.lock().unwrap() = Some(Arc::new(move || {
            let Some(inner) = weak.upgrade() else {
                return Ok(());
            };
            Registry {
                inner,
                fresh: false,
                lifecycle_owner: false,
            }
            .revoke_recovery(&terminating_id)
        }));
        let weak = Arc::downgrade(&self.inner);
        let notify_id = id.to_owned();
        *pane.shared.on_finish.lock().unwrap() = Some(Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                let _ = Registry {
                    inner,
                    fresh: false,
                    lifecycle_owner: false,
                }
                .record_completion(&notify_id);
            }
        }));
    }
    fn drain_completions(&self) -> Result<bool> {
        let completed = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            state
                .record
                .registry
                .panes
                .iter()
                .filter(|p| p.workspace_id.is_some() && p.status == PaneStatus::Exited)
                .map(|p| p.id.clone())
                .collect::<Vec<_>>()
        };
        let pending = !completed.is_empty();
        for id in completed {
            self.record_completion(&id)?;
        }
        Ok(self.drain_graphical_completions()? || pending)
    }
    fn forget(&self, id: &str, control: Option<&control::ControlOrigin<'_>>) -> Result<Value> {
        let pane = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            let info = state
                .record
                .registry
                .panes
                .iter()
                .find(|pane| pane.id == id)
                .context("unknown pane")?;
            ensure!(
                info.status != PaneStatus::Running,
                "cannot forget a running pane; terminate it explicitly first"
            );
            state.live.get(id).cloned()
        };
        // Serialize only this retired pane's authority changes. A request that already
        // cloned the handle checks forgotten again after this gate before attaching.
        let _view_policy = pane
            .as_ref()
            .map(|pane| pane.shared.view_policy.lock().unwrap());
        if let Some(pane) = &pane {
            let lifecycle = pane.shared.published.lock().unwrap().lifecycle.clone();
            ensure!(
                matches!(lifecycle.as_str(), "exited" | "terminated"),
                "pane execution has not completed; cannot forget"
            );
            let mut authority = pane.shared.authority.lock().unwrap();
            authority.expire(std::time::Instant::now());
            ensure!(
                authority.views.is_empty(),
                "pane still has active views; detach them before forgetting"
            );
        }
        self.observe_control(control)?;
        let _transaction = self.inner.transaction.lock().unwrap();
        self.authorize_control(control)?;
        let mut next = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(!state.closing, SessionClosing("daemon is shutting down"));
            ensure!(
                !self.session_end_requested(),
                SessionClosing("session has ended")
            );
            ensure!(
                !state.resuming.values().any(|attempt| attempt.source == id),
                "pane busy: native resume in progress"
            );
            let info = state
                .record
                .registry
                .panes
                .iter()
                .find(|pane| pane.id == id)
                .context("unknown pane")?;
            if let Some(workspace_id) = &info.workspace_id {
                workspace_available(&state, workspace_id)?;
            }
            if let Some(window_id) = &info.window_id {
                window_available(&state, window_id)?;
            }
            ensure!(
                info.status != PaneStatus::Running,
                "cannot forget a running pane"
            );
            for workspace in &state.record.registry.workspaces {
                for window in &workspace.windows {
                    ensure!(
                        !window
                            .layout
                            .as_ref()
                            .is_some_and(|layout| layout.contains(id)),
                        "pane is still referenced by window {}; remove its layout references first",
                        window.id
                    );
                }
            }
            state.record.clone()
        };
        if let Some(info) = next.registry.panes.iter().find(|p| p.id == id)
            && let (Some(workspace_id), Some(window_id)) = (&info.workspace_id, &info.window_id)
        {
            let w = next
                .registry
                .workspaces
                .iter_mut()
                .find(|w| &w.id == workspace_id)
                .context("unknown workspace")?;
            let window = w
                .windows
                .iter_mut()
                .find(|w| &w.id == window_id)
                .context("unknown window")?;
            window.revision = next_revision(window.revision)?;
            w.revision = next_revision(w.revision)?;
        }
        let (workspace_id, window_id) = next
            .registry
            .panes
            .iter()
            .find(|pane| pane.id == id)
            .map(|pane| (pane.workspace_id.clone(), pane.window_id.clone()))
            .unwrap_or_default();
        next.registry.panes.retain(|pane| pane.id != id);
        next.remove_recovery(id);
        next.directories.remove(id);
        next.automatic_titles.remove(id);
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        let registry = commit_projected(
            &self.inner,
            next,
            |state| {
                if let Some(pane) = &pane {
                    pane.shared
                        .forgotten
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                state.live.remove(id);
                state.closing_panes.remove(id);
            },
            |state| {
                response_snapshot_target(
                    state,
                    control,
                    workspace_id.as_deref().map(|id| (id, window_id.as_deref())),
                )
            },
        )?;
        Ok(
            json!({"registry":registry,"pane_id":id,"workspace_id":workspace_id,"window_id":window_id}),
        )
    }
    fn record_completion(&self, id: &str) -> Result<()> {
        let pane = { self.inner.state.lock().unwrap().live.get(id).cloned() };
        let Some(pane) = pane else {
            return Ok(());
        };
        let (status, exit_code) = {
            let p = pane.shared.published.lock().unwrap();
            let status = match p.lifecycle.as_str() {
                "exited" | "terminated" => PaneStatus::Exited,
                // Faults keep their projections visible for inspection.
                "fault" => PaneStatus::Stopped,
                _ => return Ok(()),
            };
            (status, p.exit_code.map(|code| code as i32))
        };
        self.withdraw_notifications(&pane);
        self.inner.captures.lock().unwrap().retire_pane(id);
        self.inner.channels.reconcile_retired_work();
        let unbound_restore = {
            let mut state = self.inner.state.lock().unwrap();
            state.discard_coordinator_resume(id);
            let unbound = state
                .resuming
                .remove(id)
                .is_some_and(|attempt| attempt.source == id);
            if unbound {
                state.failed_restores.insert(id.to_owned());
            }
            unbound || state.failed_restores.contains(id)
        };
        self.inner.agents.retire_pane(id);
        self.role_launches_changed();
        {
            let mut published = pane.shared.published.lock().unwrap();
            published.recovery_title.end();
            pane.shared
                .status_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            published.status.clear();
            published.status_changed_at_ms.clear();
            published.program_identity = None;
            pane.shared
                .status_reset
                .store(true, std::sync::atomic::Ordering::Release);
        }
        pane.shared.changes.notify();
        let _transaction = self.inner.transaction.lock().unwrap();
        let (mut next, closing, reserved) = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            if !state
                .live
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(&current.shared, &pane.shared))
            {
                return Ok(());
            }
            let reserved = state.restore_batch
                || unbound_restore
                || state
                    .record
                    .registry
                    .panes
                    .iter()
                    .find(|p| p.id == id)
                    .and_then(|p| p.workspace_id.as_ref())
                    .is_some_and(|id| {
                        state.closing_workspaces.contains(id) || state.spawn_workspaces.contains(id)
                    })
                || state.closing_document_panes.contains(id)
                || workspace_creation_pending(&state);
            let mut next = state.record.clone();
            recovery::save_title(&state, &mut next, id);
            (next, state.closing, reserved)
        };
        let Some(info) = next.registry.panes.iter_mut().find(|pane| pane.id == id) else {
            // A concurrent successful PaneForget may retire an already-completed handle.
            return Ok(());
        };
        if info.status == status
            && info.exit_code == exit_code
            && (status != PaneStatus::Exited || info.workspace_id.is_none() || closing || reserved)
        {
            return Ok(());
        }
        info.status = if unbound_restore {
            PaneStatus::Stopped
        } else {
            status
        };
        info.exit_code = exit_code;
        info.foreground_cwd = None;
        info.harness = None;
        info.harness_status = None;
        info.harness_status_changed_at_ms = None;
        info.project = None;
        if !closing {
            next.gui_replacements
                .retain(|_, entry| entry.shell_id != id);
        }
        let retired_workspace = if status == PaneStatus::Exited && !closing && !reserved {
            close_membership(&mut next.registry, id)?
        } else {
            false
        };
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        commit_projected(
            &self.inner,
            next,
            |_| {
                if retired_workspace {
                    self.inner.channels.retire_workspace();
                }
            },
            |_| (),
        )?;
        drop(_transaction);
        self.notify_session_end();
        // Keep the final in-memory scene readable until daemon shutdown; no pixels go to disk.
        Ok(())
    }
    fn close_documents(
        &self,
        workspace_id: &str,
        window_id: Option<&str>,
        revision: u64,
        control: Option<&control::ControlOrigin<'_>>,
        support: wire::ReplySupport,
        author: chat::Author,
    ) -> Result<Value> {
        self.observe_control(control)?;
        let (panes, graphical_sources, closing_documents, reserves_workspace) = {
            let _transaction = self.inner.transaction.lock().unwrap();
            self.authorize_control(control)?;
            let mut state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            workspace_available(&state, workspace_id)?;
            graphical::guard_graphical_window(
                &state.record.registry,
                support.graphical_panes,
                workspace_id,
                window_id,
            )?;
            if let Some(window_id) = window_id {
                chat::guard_close(&state.record.registry, support, author, window_id)?;
            }
            let w = state
                .record
                .registry
                .workspaces
                .iter()
                .find(|w| w.id == workspace_id)
                .context("unknown workspace")?;
            if window_id.is_none() {
                if let Some(window) = w
                    .windows
                    .iter()
                    .find(|window| state.closing_windows.contains(&window.id))
                {
                    bail!(RegistryBusy {
                        target_id: window.id.clone()
                    });
                }
            } else if let Some(window_id) = window_id {
                window_available(&state, window_id)?;
            }
            // The last available window owns the workspace/session transition.
            // Other window closes reserve only their own window and pane documents.
            let reserves_workspace = window_id.is_none_or(|closing| {
                !w.windows.iter().any(|window| {
                    window.id != closing
                        && !state.closing_windows.contains(&window.id)
                        && !chat::sole_member(&state.record.registry, workspace_id, &window.id)
                })
            });
            if reserves_workspace {
                ensure!(
                    !workspace_creation_pending(&state),
                    "session busy: workspace creation in progress"
                );
            }
            if let Some(id) = window_id {
                let window = w
                    .windows
                    .iter()
                    .find(|w| w.id == id)
                    .context("unknown window")?;
                ensure!(
                    window.revision == revision,
                    "stale window revision for {id}: current {}",
                    window.revision
                );
            } else {
                ensure!(
                    w.revision == revision,
                    "stale workspace revision for {workspace_id}: current {}",
                    w.revision
                );
            }
            let panes = state
                .record
                .registry
                .panes
                .iter()
                .filter(|p| {
                    p.workspace_id.as_deref() == Some(workspace_id)
                        && window_id.is_none_or(|id| p.window_id.as_deref() == Some(id))
                })
                .filter_map(|p| state.live.get(&p.id).cloned())
                .collect::<Vec<_>>();
            let removed = state
                .record
                .registry
                .panes
                .iter()
                .filter(|pane| {
                    pane.workspace_id.as_deref() == Some(workspace_id)
                        && window_id.is_none_or(|id| pane.window_id.as_deref() == Some(id))
                })
                .map(|pane| pane.id.clone())
                .chain(
                    state
                        .record
                        .registry
                        .graphical_panes
                        .iter()
                        .filter(|pane| {
                            pane.workspace_id == workspace_id
                                && window_id.is_none_or(|id| pane.window_id == id)
                        })
                        .map(|pane| pane.id.clone()),
                )
                .chain(
                    chat::of(&state.record.registry, workspace_id)
                        .filter(|pane| window_id.is_none_or(|id| pane.window_id == id))
                        .map(|pane| pane.id.clone()),
                )
                .collect::<BTreeSet<_>>();
            ensure!(
                !state.resuming.iter().any(|(id, attempt)| removed.contains(&attempt.source) && !removed.contains(id)),
                "workspace busy: native resume in progress"
            );
            let mut next = state.record.clone();
            next.recoveries.retain(|id, _| !removed.contains(id));
            next.recovery_titles.retain(|id, _| !removed.contains(id));
            next.automatic.retain(|id, _| !removed.contains(id));
            next.channel_participants
                .retain(|id, _| !removed.contains(id));
            for (id, attempt) in &state.resuming {
                if removed.contains(id) {
                    next.remove_recovery(&attempt.source);
                }
            }
            if next.recoveries != state.record.recoveries {
                next.registry.revision = next_revision(next.registry.revision)?;
                drop(state);
                commit_projected(&self.inner, next, |_| {}, |_| ())?;
                state = self.inner.state.lock().unwrap();
            }
            if reserves_workspace {
                state.closing_workspaces.insert(workspace_id.to_owned());
            }
            if let Some(window_id) = window_id {
                state.closing_windows.insert(window_id.to_owned());
            }
            state
                .pending_coordinators
                .retain(|_, intent| !removed.contains(&intent.pane_id));
            state.closing_document_panes.extend(removed.iter().cloned());
            let graphical_sources = removed
                .iter()
                .filter_map(|id| {
                    state
                        .graphical_sources
                        .get(id)
                        .map(|source| (id.clone(), source.clone()))
                })
                .collect::<Vec<_>>();
            (panes, graphical_sources, removed, reserves_workspace)
        };
        // Native waits must not hold the durable writer or global state locks.
        let mut failures = Vec::new();
        let graphical_deadline = graphical::cleanup_deadline();
        for (_, source) in &graphical_sources {
            source.request_stop();
        }
        for pane in panes {
            if let Err(error) = pane.request(PaneRequest::Shutdown) {
                failures.push(format!("{}: {error:#}", pane.shared.pane_id));
            }
            if let Err(error) = self.record_completion(&pane.shared.pane_id) {
                failures.push(format!("{} completion: {error:#}", pane.shared.pane_id));
            }
        }
        for (id, source) in graphical_sources {
            if let Err(error) = source.wait_stopped(graphical_deadline) {
                failures.push(format!("{id}: {error:#}"));
            }
        }
        let result = (|| -> Result<Value> {
            let _transaction = self.inner.transaction.lock().unwrap();
            let mut next = {
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                ensure!(
                    failures.is_empty(),
                    "partial close; executions may already have terminated: {}",
                    failures.join("; ")
                );
                state.record.clone()
            };
            for pane in &mut next.registry.panes {
                if pane.workspace_id.as_deref() == Some(workspace_id)
                    && window_id.is_none_or(|id| pane.window_id.as_deref() == Some(id))
                {
                    pane.workspace_id = None;
                    pane.window_id = None;
                }
            }
            next.registry
                .graphical_panes
                .retain(|pane| !closing_documents.contains(&pane.id));
            next.registry
                .chat_panes
                .retain(|pane| !closing_documents.contains(&pane.id));
            if let Some(window_id) = window_id {
                let w = next
                    .registry
                    .workspaces
                    .iter_mut()
                    .find(|w| w.id == workspace_id)
                    .context("workspace disappeared during close")?;
                w.windows.retain(|w| w.id != window_id);
                w.revision = next_revision(w.revision)?;
                chat::retire_workspace(&mut next.registry, workspace_id);
            } else {
                next.registry.workspaces.retain(|w| w.id != workspace_id);
            }
            next.registry.revision = next_revision(next.registry.revision)?;
            validate_record(&next)?;
            let workspace_removed = !next
                .registry
                .workspaces
                .iter()
                .any(|w| w.id == workspace_id);
            commit_projected(
                &self.inner,
                next,
                |state| {
                    state
                        .graphical_sources
                        .retain(|id, _| !closing_documents.contains(id));
                    if workspace_removed {
                        self.inner.channels.retire_workspace();
                    }
                },
                |state| response_snapshot(state, control),
            )
            .context("close executions completed but document persistence failed; restart required")
        })();
        {
            let mut state = self.inner.state.lock().unwrap();
            if reserves_workspace {
                state.closing_workspaces.remove(workspace_id);
            }
            if let Some(window_id) = window_id {
                state.closing_windows.remove(window_id);
            }
            state
                .closing_document_panes
                .retain(|id| !closing_documents.contains(id));
        }
        if reserves_workspace {
            self.inner.channels.invalidate();
        }
        let drained = self.drain_completions();
        self.notify_session_end();
        let registry = result.context("close may already have terminated executions; inspect durable registry before another action")?;
        let registry = if drained.context(
            "close committed but deferred completion failed; inspect before another action",
        )? {
            response_snapshot(&self.inner.state.lock().unwrap(), control)
        } else {
            registry
        };
        let workspace_closed = !registry["workspaces"].as_array().is_some_and(|workspaces| {
            workspaces
                .iter()
                .any(|workspace| workspace["id"] == workspace_id)
        });
        crate::diagnostics::record(
            "document.close",
            Some(window_id.unwrap_or(workspace_id)),
            "completed",
        );
        Ok(json!({
            "registry":registry,"workspace_id":workspace_id,"window_id":window_id,
            "workspace_closed":workspace_closed,"window_closed":window_id.is_some(),
            "closed_pane_ids":closing_documents,
        }))
    }
    /// Shuts down live executions and backend services while retaining durable
    /// workspace and recovery intent.
    ///
    /// Flushes directory observations before teardown, closes mutation admission,
    /// revokes harness control and client attachments, and waits for accepted
    /// spawns to finish or abort. The state-root lease remains held by the
    /// registry handles. Concurrent and repeated calls join the same teardown
    /// and retain its outcome without repeating process observations or cleanup.
    ///
    /// # Errors
    ///
    /// Continues teardown after individual failures and returns the first
    /// recorded directory, service, pane-shutdown, or completion-persistence
    /// error. An error does not mean teardown was rolled back.
    pub fn shutdown(&self) -> Result<()> {
        self.shutdown_once(false)
    }

    pub(crate) fn shutdown_preserving_coordinators(&self) -> Result<()> {
        self.shutdown_once(true)
    }

    fn shutdown_once(&self, preserve_coordinators: bool) -> Result<()> {
        let mut completed = self.inner.shutdown_result.lock().unwrap();
        if let Some(result) = &*completed {
            return result
                .as_ref()
                .copied()
                .map_err(|error| anyhow::anyhow!("{error}"));
        }
        let result = self.shutdown_inner(preserve_coordinators);
        *completed = Some(
            result
                .as_ref()
                .copied()
                .map_err(|error| format!("{error:#}")),
        );
        result
    }
    fn shutdown_inner(&self, preserve_coordinators: bool) -> Result<()> {
        // Observe while the process tree still exists; never derive intent from teardown.
        self.checkpoint_processes();
        let directory_capture = self.flush_directories();
        let coordinator_checkpoint = if preserve_coordinators
            && directory_capture.is_ok()
            && !self.session_end_requested()
        {
            self.checkpoint_coordinators()
        } else {
            Ok(None)
        };
        let (panes, graphical_sources) = {
            let _transaction = self.inner.transaction.lock().unwrap();
            let mut state = self.inner.state.lock().unwrap();
            state.closing = true;
            let graphical_sources = std::mem::take(&mut state.graphical_sources);
            let mut captures = self.inner.captures.lock().unwrap();
            for launch in captures.launches.values() {
                launch.control.revoke();
            }
            captures.launches.clear();
            self.inner.changed.notify_all();
            (
                state.live.values().cloned().collect::<Vec<_>>(),
                graphical_sources,
            )
        };
        let graphical_deadline = graphical::cleanup_deadline();
        for source in graphical_sources.values() {
            source.request_stop();
        }
        self.inner.channels.invalidate();
        self.inner.channel_expiry.stop();
        if let Some(attention) = self.inner.standalone_attention.get() {
            attention.stop();
        }
        self.detach_all_clients("shutdown");
        self.inner.agents.shutdown();
        let forwarding = self.inner.ssh_agent.lock().unwrap().clone();
        let forwarding_shutdown = forwarding.map(|relay| relay.shutdown()).transpose();
        self.stop_projects();
        self.stop_ci();
        let (checkpoint, checkpoint_error) = match coordinator_checkpoint {
            Ok(checkpoint) => (checkpoint, None),
            Err(error) => (None, Some(error)),
        };
        let mut first_error = directory_capture
            .err()
            .or(checkpoint_error)
            .or_else(|| forwarding_shutdown.err());
        for pane in panes {
            if let Err(error) = pane.request(PaneRequest::Shutdown)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
            if let Err(error) = self.record_completion(&pane.shared.pane_id)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        for source in graphical_sources.into_values() {
            if let Err(error) = source.wait_stopped(graphical_deadline)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        // Spawns already accepted must finish/abort before ownership lease can be released.
        {
            let state = self.inner.state.lock().unwrap();
            let _state = self
                .inner
                .changed
                .wait_while(state, |s| s.spawning > 0)
                .unwrap();
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if let Some(checkpoint) = checkpoint {
            let _transaction = self.inner.transaction.lock().unwrap();
            let mut next = {
                let state = self.inner.state.lock().unwrap();
                healthy(&state)?;
                state.record.clone()
            };
            next.coordinator_checkpoint = Some(checkpoint);
            commit_projected(&self.inner, next, |_| {}, |_| ())?;
        }
        Ok(())
    }
}
fn healthy(state: &State) -> Result<()> {
    if let Some(error) = &state.durability_error {
        bail!("registry persistence failed; restart required: {error}");
    }
    Ok(())
}
fn workspace_available(state: &State, workspace_id: &str) -> Result<()> {
    ensure!(
        !state.closing_workspaces.contains(workspace_id),
        RegistryBusy {
            target_id: workspace_id.to_owned()
        }
    );
    ensure!(
        !state.spawn_workspaces.contains(workspace_id),
        WorkspaceConflict("workspace busy: pane spawn in progress".into())
    );
    Ok(())
}
fn window_available(state: &State, window_id: &str) -> Result<()> {
    ensure!(
        !state.closing_windows.contains(window_id),
        RegistryBusy {
            target_id: window_id.to_owned()
        }
    );
    Ok(())
}
fn workspace_creation_pending(state: &State) -> bool {
    state
        .spawn_workspaces
        .iter()
        .any(|id| !state.record.registry.workspaces.iter().any(|w| &w.id == id))
}
fn workspace_creation_available(state: &State) -> Result<()> {
    if !state.record.registry.workspaces.is_empty()
        && state
            .record
            .registry
            .workspaces
            .iter()
            .all(|workspace| state.closing_workspaces.contains(&workspace.id))
    {
        bail!(RegistryBusy {
            target_id: state.record.registry.workspaces[0].id.clone()
        });
    }
    Ok(())
}
fn next_revision(revision: u64) -> Result<u64> {
    revision.checked_add(1).context("revision exhausted")
}
fn terminal_unavailable(state: &State, pane_id: &str) -> &'static str {
    let chats = &state.record.registry.chat_panes;
    if chats.iter().any(|pane| pane.id == pane_id) {
        "workspace chat pane does not have a terminal, scrollback or terminal view"
    } else if state.graphical_sources.contains_key(pane_id) {
        "graphical pane does not have a terminal, scrollback or terminal view"
    } else {
        "pane is stopped; terminal contents were not recovered"
    }
}
fn spawn_layout_keeps(layout: &SpawnLayoutNode, id: &str) -> bool {
    match layout {
        SpawnLayoutNode::Existing { pane_id } => pane_id == id,
        SpawnLayoutNode::New { .. } => false,
        SpawnLayoutNode::Split { first, second, .. } => {
            spawn_layout_keeps(first, id) || spawn_layout_keeps(second, id)
        }
    }
}
fn remove_layout_pane(layout: LayoutNode, pane_id: &str) -> Option<LayoutNode> {
    match layout {
        LayoutNode::Leaf { .. } | LayoutNode::Graphical { .. } | LayoutNode::Chat { .. } => {
            (layout.pane_id() != Some(pane_id)).then_some(layout)
        }
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => match (
            remove_layout_pane(*first, pane_id),
            remove_layout_pane(*second, pane_id),
        ) {
            (Some(first), Some(second)) => Some(LayoutNode::Split {
                axis,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (first, second) => first.or(second),
        },
    }
}
fn spawn_record(
    mut next: Record,
    infos: &[PaneInfo],
    automatic_titles: &[bool],
    target: &SpawnTarget,
    layout: Option<&LayoutNode>,
    resume: Option<&recovery::ResumeAttempt>,
) -> Result<Record> {
    let info = &infos[0];
    if let SpawnTarget::Restore { pane_id, .. } = target {
        let old = next
            .registry
            .panes
            .iter_mut()
            .find(|pane| &pane.id == pane_id)
            .context("unknown saved pane")?;
        // Execution identity remains in its exact saved position. Initial CWD is
        // historical launch metadata; current directory intent has its own whitelist.
        let initial_cwd = old.cwd.clone();
        let title = std::mem::take(&mut old.title);
        *old = info.clone();
        old.cwd = initial_cwd;
        old.title = title;
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        return Ok(next);
    }
    if let SpawnTarget::CreateWorkspace {
        workspace_id, name, ..
    } = target
    {
        let name = name.clone().context("workspace name was not reserved")?;
        next.registry.workspaces.push(Workspace {
            id: workspace_id.clone(),
            name,
            revision: 1,
            windows: Vec::new(),
        });
        chat::provision(&mut next.registry, workspace_id)?;
    }
    if let (Some(workspace_id), Some(window_id)) = (&info.workspace_id, &info.window_id) {
        let workspace = next
            .registry
            .workspaces
            .iter_mut()
            .find(|w| &w.id == workspace_id)
            .context("unknown workspace")?;
        if matches!(
            target,
            SpawnTarget::CreateWorkspace { .. } | SpawnTarget::CreateWindow { .. }
        ) {
            let requested = match target {
                SpawnTarget::CreateWindow { name, .. } => name.as_deref(),
                _ => None,
            };
            let name = available_name(
                requested,
                if matches!(target, SpawnTarget::CreateWorkspace { .. }) {
                    "Shell"
                } else {
                    "Window"
                },
                workspace.windows.iter().map(|w| w.name.as_str()),
            )?;
            workspace.windows.push(Window {
                id: window_id.clone(),
                name,
                revision: 1,
                layout: None,
            });
        }
        let window = workspace
            .windows
            .iter_mut()
            .find(|w| &w.id == window_id)
            .context("unknown window")?;
        if let SpawnTarget::Reopen { pane_id, .. } = target {
            let layout = window
                .layout
                .as_mut()
                .context("window layout does not reference pane")?;
            replace_layout_pane(layout, pane_id, &info.id);
            let old = next
                .registry
                .panes
                .iter_mut()
                .find(|p| &p.id == pane_id)
                .context("unknown pane")?;
            old.workspace_id = None;
            old.window_id = None;
        } else if matches!(target, SpawnTarget::Place { .. }) {
            window.layout = Some(layout.context("bound spawn requires layout")?.clone());
        } else {
            window.layout = Some(LayoutNode::Leaf {
                pane_id: info.id.clone(),
            });
        }
        window.revision = next_revision(window.revision)?;
        workspace.revision = next_revision(workspace.revision)?;
    }
    let resumed_title = resume
        .map(|attempt| {
            let source = next
                .registry
                .panes
                .iter()
                .find(|pane| pane.id == attempt.source)
                .context("unknown recovery pane")?;
            Ok::<_, anyhow::Error>((
                source.title.clone(),
                next.automatic_titles.contains(&source.id),
            ))
        })
        .transpose()?;
    next.registry.panes.extend_from_slice(infos);
    let first_new = next.registry.panes.len() - infos.len();
    for (index, (info, automatic)) in infos.iter().zip(automatic_titles).enumerate() {
        if let Some((title, automatic)) = &resumed_title {
            next.registry.panes[first_new + index]
                .title
                .clone_from(title);
            if *automatic {
                next.automatic_titles.insert(info.id.clone());
            }
            continue;
        }
        if *automatic {
            let inherited = match target {
                SpawnTarget::Reopen { pane_id, .. } if !next.automatic_titles.contains(pane_id) => {
                    next.registry
                        .panes
                        .iter()
                        .find(|pane| &pane.id == pane_id)
                        .map(|pane| pane.title.clone())
                }
                _ => None,
            };
            if let Some(title) = inherited {
                next.registry.panes[first_new + index].title = title;
            } else {
                next.automatic_titles.insert(info.id.clone());
            }
        }
    }
    next.registry.revision = next_revision(next.registry.revision)?;
    validate_record(&next)?;
    Ok(next)
}
fn replace_layout_pane(layout: &mut LayoutNode, old: &str, new: &str) {
    match layout {
        LayoutNode::Leaf { pane_id } => {
            if pane_id == old {
                *pane_id = new.to_owned();
            }
        }
        LayoutNode::Graphical { .. } | LayoutNode::Chat { .. } => {}
        LayoutNode::Split { first, second, .. } => {
            replace_layout_pane(first, old, new);
            replace_layout_pane(second, old, new);
        }
    }
}
fn workspace<'a>(
    r: &'a mut RegistrySnapshot,
    id: &str,
    revision: u64,
) -> Result<&'a mut Workspace> {
    let w = r
        .workspaces
        .iter_mut()
        .find(|w| w.id == id)
        .context("unknown workspace")?;
    ensure!(
        w.revision == revision,
        "stale workspace revision for {id}: current {}",
        w.revision
    );
    Ok(w)
}
fn find_window<'a>(
    r: &'a RegistrySnapshot,
    workspace_id: &str,
    window_id: &str,
) -> Result<&'a Window> {
    r.workspaces
        .iter()
        .find(|w| w.id == workspace_id)
        .context("unknown workspace")?
        .windows
        .iter()
        .find(|w| w.id == window_id)
        .context("unknown window")
}
fn window<'a>(workspace: &'a mut Workspace, id: &str, revision: u64) -> Result<&'a mut Window> {
    let w = workspace
        .windows
        .iter_mut()
        .find(|w| w.id == id)
        .context("unknown window")?;
    ensure!(
        w.revision == revision,
        "stale window revision for {id}: current {}",
        w.revision
    );
    Ok(w)
}
fn check_spawn_window(
    r: &RegistrySnapshot,
    workspace_id: Option<&str>,
    window_id: Option<&str>,
    revision: Option<u64>,
) -> Result<()> {
    match (workspace_id, window_id, revision) {
        (Some(workspace_id), Some(window_id), Some(revision)) => {
            let w = find_window(r, workspace_id, window_id)?;
            ensure!(
                w.revision == revision,
                "stale window revision for {window_id}: current {}",
                w.revision
            );
        }
        (None, None, None) => {}
        _ => bail!("bound spawn requires workspace_id, window_id and expected_revision together"),
    }
    Ok(())
}
fn available_name<'a>(
    requested: Option<&str>,
    base: &str,
    existing: impl Iterator<Item = &'a str>,
) -> Result<String> {
    if let Some(name) = requested.filter(|name| !name.trim().is_empty()) {
        valid_name(name)?;
        return Ok(name.to_owned());
    }
    let existing: BTreeSet<_> = existing.collect();
    // Among n existing names, at least one of n + 1 candidates is unused.
    for suffix in 1..=existing.len() + 1 {
        let name = if suffix == 1 {
            base.to_owned()
        } else {
            format!("{base} {suffix}")
        };
        if !existing.contains(name.as_str()) {
            return Ok(name);
        }
    }
    bail!("name space exhausted")
}
fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control),
        "invalid name"
    );
    Ok(())
}
fn existing_spawn_layout(node: &LayoutNode) -> SpawnLayoutNode {
    match node {
        LayoutNode::Leaf { pane_id }
        | LayoutNode::Graphical { pane_id }
        | LayoutNode::Chat { pane_id } => SpawnLayoutNode::Existing {
            pane_id: pane_id.clone(),
        },
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => SpawnLayoutNode::Split {
            axis: *axis,
            ratio: *ratio,
            first: Box::new(existing_spawn_layout(first)),
            second: Box::new(existing_spawn_layout(second)),
        },
    }
}
/// Validates volatile defaults without opening storage or running a program.
///
/// Rejects empty or excessive arguments and nonabsolute or NUL-containing paths.
pub fn validate_spawn_defaults(defaults: &SpawnDefaults) -> Result<()> {
    if let Some(shell) = &defaults.shell {
        let bytes = shell.as_os_str().as_encoded_bytes();
        ensure!(
            !bytes.is_empty() && bytes.len() <= 4096 && !bytes.contains(&0),
            "invalid owner shell path"
        );
    }
    validate_spawn_arguments(&defaults.argv, &defaults.cwd, &defaults.home)
}
fn validate_spawn_arguments(argv: &[String], cwd: &Path, home: &Path) -> Result<()> {
    validate_spawn_command(argv, cwd)?;
    ensure!(
        home.is_absolute() && !home.as_os_str().as_encoded_bytes().contains(&0),
        "invalid spawn paths"
    );
    Ok(())
}

fn validate_spawn_command(argv: &[impl AsRef<std::ffi::OsStr>], cwd: &Path) -> Result<()> {
    ensure!(
        !argv.is_empty()
            && !argv[0].as_ref().is_empty()
            && argv.len() <= 256
            && argv.iter().map(|arg| arg.as_ref().len()).sum::<usize>() <= 128 * 1024
            && argv
                .iter()
                .all(|arg| !arg.as_ref().as_encoded_bytes().contains(&0)),
        "invalid or excessive argv"
    );
    ensure!(
        cwd.is_absolute() && !cwd.as_os_str().as_encoded_bytes().contains(&0),
        "invalid spawn paths"
    );
    Ok(())
}
pub(crate) fn validate_spawn_intent(spec: &PaneSpawnSpec) -> Result<&str> {
    valid_size(spec.size)?;
    validate_spawn_arguments(&spec.argv, &spec.cwd, &spec.home)?;
    let title = spec.title.as_deref().unwrap_or_else(|| {
        Path::new(&spec.argv[0])
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    });
    valid_name(title)?;
    Ok(title)
}
fn validate_spawn_spec(spec: &PaneSpawnSpec) -> Result<String> {
    validate_spawn_intent(spec).map(str::to_owned)
}
fn resolve_spawn_layout(
    node: &SpawnLayoutNode,
    refs: &BTreeMap<String, String>,
    registry: &RegistrySnapshot,
) -> Result<LayoutNode> {
    fn walk(
        node: &SpawnLayoutNode,
        refs: &BTreeMap<String, String>,
        registry: &RegistrySnapshot,
        seen: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<LayoutNode> {
        ensure!(depth <= MAX_LAYOUT_DEPTH, "layout depth limit");
        Ok(match node {
            SpawnLayoutNode::Existing { pane_id } => {
                if registry
                    .graphical_panes
                    .iter()
                    .any(|pane| &pane.id == pane_id)
                {
                    LayoutNode::Graphical {
                        pane_id: pane_id.clone(),
                    }
                } else if registry.chat_panes.iter().any(|pane| &pane.id == pane_id) {
                    LayoutNode::Chat {
                        pane_id: pane_id.clone(),
                    }
                } else {
                    ensure!(
                        registry.panes.iter().any(|pane| &pane.id == pane_id),
                        "layout refers to unknown existing pane"
                    );
                    LayoutNode::Leaf {
                        pane_id: pane_id.clone(),
                    }
                }
            }
            SpawnLayoutNode::New { reference } => {
                let pane_id = refs.get(reference).context("unknown pane reference")?;
                ensure!(
                    seen.insert(reference.clone()),
                    "duplicate pane reference in layout"
                );
                LayoutNode::Leaf {
                    pane_id: pane_id.clone(),
                }
            }
            SpawnLayoutNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                ensure!(
                    (1..1000).contains(ratio),
                    "split ratio must be 1..999 thousandths"
                );
                LayoutNode::Split {
                    axis: *axis,
                    ratio: *ratio,
                    first: Box::new(walk(first, refs, registry, seen, depth + 1)?),
                    second: Box::new(walk(second, refs, registry, seen, depth + 1)?),
                }
            }
        })
    }
    let mut seen = BTreeSet::new();
    let layout = walk(node, refs, registry, &mut seen, 0)?;
    ensure!(
        seen.len() == refs.len(),
        "layout must include every new pane exactly once"
    );
    Ok(layout)
}
/// The panes a window's layout may refer to.
struct LayoutOwner<'a> {
    panes: &'a BTreeMap<&'a str, &'a PaneInfo>,
    graphical: &'a BTreeMap<&'a str, &'a GraphicalPaneInfo>,
    chat: Option<&'a ChatPaneInfo>,
    workspace_id: &'a str,
    window_id: &'a str,
}

impl LayoutOwner<'_> {
    fn validate(&self, node: &LayoutNode) -> Result<()> {
        self.walk(node, &mut BTreeSet::new(), 0)
    }

    fn walk<'n>(
        &self,
        node: &'n LayoutNode,
        seen: &mut BTreeSet<&'n str>,
        depth: usize,
    ) -> Result<()> {
        ensure!(depth <= MAX_LAYOUT_DEPTH, "layout depth limit");
        if let Some(pane_id) = node.pane_id() {
            ensure!(seen.insert(pane_id), "duplicate pane in workspace layout");
        }
        match node {
            LayoutNode::Leaf { pane_id } => {
                let pane = self
                    .panes
                    .get(pane_id.as_str())
                    .context("layout refers to unknown pane")?;
                ensure!(
                    pane.workspace_id.as_deref() == Some(self.workspace_id)
                        && pane.window_id.as_deref() == Some(self.window_id),
                    "layout pane belongs to another workspace/window"
                );
            }
            LayoutNode::Graphical { pane_id } => {
                let pane = self
                    .graphical
                    .get(pane_id.as_str())
                    .context("layout refers to unknown graphical pane")?;
                ensure!(
                    pane.workspace_id == self.workspace_id && pane.window_id == self.window_id,
                    "layout pane belongs to another workspace/window"
                );
            }
            LayoutNode::Chat { pane_id } => ensure!(
                self.chat
                    .is_some_and(|pane| pane.id == *pane_id && pane.window_id == self.window_id),
                "layout refers to another window's chat pane"
            ),
            LayoutNode::Split {
                ratio,
                first,
                second,
                ..
            } => {
                ensure!(
                    (1..1000).contains(ratio),
                    "split ratio must be 1..999 thousandths"
                );
                self.walk(first, seen, depth + 1)?;
                self.walk(second, seen, depth + 1)?;
            }
        }
        Ok(())
    }
}
fn workspace_exists(state: &State, workspace_id: &str) -> bool {
    state
        .record
        .registry
        .workspaces
        .iter()
        .any(|w| w.id == workspace_id)
}

fn close_membership(r: &mut RegistrySnapshot, pane_id: &str) -> Result<bool> {
    let (workspace_id, window_id) = if let Some(pane) = r.panes.iter_mut().find(|p| p.id == pane_id)
    {
        let (Some(workspace_id), Some(window_id)) =
            (pane.workspace_id.take(), pane.window_id.take())
        else {
            return Ok(false);
        };
        (workspace_id, window_id)
    } else if let Some(index) = r.graphical_panes.iter().position(|pane| pane.id == pane_id) {
        let pane = r.graphical_panes.remove(index);
        (pane.workspace_id, pane.window_id)
    } else {
        return Ok(false);
    };
    let w = r
        .workspaces
        .iter_mut()
        .find(|w| w.id == workspace_id)
        .context("unknown owning workspace")?;
    let window = w
        .windows
        .iter_mut()
        .find(|w| w.id == window_id)
        .context("unknown owning window")?;
    window.layout = window
        .layout
        .take()
        .and_then(|layout| remove_layout_pane(layout, pane_id));
    window.revision = next_revision(window.revision)?;
    let occupied = chat::executes(r, &workspace_id, Some(&window_id))
        || chat::of(r, &workspace_id).is_some_and(|pane| pane.window_id == window_id);
    let w = r
        .workspaces
        .iter_mut()
        .find(|w| w.id == workspace_id)
        .context("unknown owning workspace")?;
    if !occupied {
        w.windows.retain(|w| w.id != window_id);
    }
    w.revision = next_revision(w.revision)?;
    Ok(chat::retire_workspace(r, &workspace_id))
}
fn validate_record(record: &Record) -> Result<()> {
    ensure!(
        record.version == STORAGE_VERSION,
        "unsupported registry storage version"
    );
    let r = &record.registry;
    let mut panes = BTreeMap::new();
    for pane in &r.panes {
        ensure!(
            Uuid::parse_str(&pane.id).is_ok() && panes.insert(pane.id.as_str(), pane).is_none(),
            "invalid or duplicate pane id"
        );
        valid_name(&pane.title)?;
        ensure!(
            pane.cwd.is_absolute() && pane.home.is_absolute(),
            "invalid persisted pane paths"
        );
    }
    let mut graphical = BTreeMap::new();
    for pane in &r.graphical_panes {
        ensure!(
            Uuid::parse_str(&pane.id).is_ok()
                && !panes.contains_key(pane.id.as_str())
                && graphical.insert(pane.id.as_str(), pane).is_none(),
            "invalid or duplicate graphical pane id"
        );
        valid_name(&pane.title)?;
    }
    ensure!(
        record
            .automatic_titles
            .iter()
            .all(|id| panes.contains_key(id.as_str())),
        "automatic title refers to unknown pane"
    );
    ensure!(
        record.recoveries.len() <= r.panes.len(),
        "recovery descriptor limit"
    );
    for (id, descriptor) in &record.recoveries {
        ensure!(
            panes.contains_key(id.as_str()),
            "recovery refers to unknown pane"
        );
        recovery::validate(descriptor)?;
    }
    let mut participants = BTreeSet::new();
    for (id, participant) in &record.channel_participants {
        ensure!(
            record.recoveries.contains_key(id)
                && Uuid::parse_str(&participant.workspace_id).is_ok()
                && Uuid::parse_str(participant.id.as_ref()).is_ok()
                && participants.insert(&participant.id),
            "invalid saved channel participant"
        );
    }
    for (id, title) in &record.recovery_titles {
        ensure!(
            record.recoveries.contains_key(id) && record.automatic_titles.contains(id),
            "retained recovery title requires automatic label and recovery descriptor"
        );
        valid_name(title)?;
    }
    for (id, directory) in &record.directories {
        ensure!(
            panes.contains_key(id.as_str()),
            "directory refers to unknown pane"
        );
        directories::validate(&directory.cwd)?;
    }
    for (id, descriptor) in &record.automatic {
        ensure!(
            record.recoveries.get(id) == Some(descriptor),
            "automatic native intent requires a verified recovery descriptor"
        );
        recovery::validate(descriptor)?;
    }
    let mut workspaces = BTreeMap::new();
    for w in &r.workspaces {
        ensure!(
            Uuid::parse_str(&w.id).is_ok()
                && !workspaces.contains_key(w.id.as_str())
                && w.revision > 0,
            "invalid workspace identity/revision"
        );
        valid_name(&w.name)?;
        let mut window_ids = BTreeSet::new();
        for window in &w.windows {
            ensure!(
                Uuid::parse_str(&window.id).is_ok()
                    && window_ids.insert(window.id.as_str())
                    && window.revision > 0,
                "invalid window identity/revision"
            );
            valid_name(&window.name)?;
            if let Some(node) = &window.layout {
                LayoutOwner {
                    panes: &panes,
                    graphical: &graphical,
                    chat: chat::of(r, &w.id),
                    workspace_id: &w.id,
                    window_id: &window.id,
                }
                .validate(node)?;
            }
        }
        workspaces.insert(w.id.as_str(), window_ids);
    }
    for pane in &r.panes {
        match (&pane.workspace_id, &pane.window_id) {
            (Some(workspace_id), Some(window_id)) => {
                let windows = workspaces
                    .get(workspace_id.as_str())
                    .context("unknown workspace")?;
                ensure!(windows.contains(window_id.as_str()), "unknown window");
            }
            (None, None) => {}
            _ => bail!("pane requires paired workspace/window membership"),
        }
    }
    for pane in &r.graphical_panes {
        let windows = workspaces
            .get(pane.workspace_id.as_str())
            .context("unknown graphical workspace")?;
        ensure!(
            windows.contains(pane.window_id.as_str()),
            "unknown graphical window"
        );
    }
    chat::validate(
        r,
        |id| panes.contains_key(id) || graphical.contains_key(id),
        |workspace, window| {
            workspaces
                .get(workspace)
                .is_some_and(|windows| windows.contains(window))
        },
    )
}
pub(crate) fn private_directory(root: &Path) -> Result<()> {
    if !root.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
    }
    let m = fs::symlink_metadata(root)?;
    ensure!(
        m.is_dir()
            && m.uid() == rustix::process::geteuid().as_raw()
            && m.permissions().mode() & 0o077 == 0,
        "state root must be private, current-user-owned directory"
    );
    Ok(())
}
pub(crate) fn check_file(file: &File) -> Result<()> {
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() <= 1
            && m.uid() == rustix::process::geteuid().as_raw()
            && m.permissions().mode() & 0o077 == 0,
        "registry file must be private and current-user-owned"
    );
    Ok(())
}
fn read_record(root: &Path) -> Result<Option<Record>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("registry.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    check_file(&file)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_REGISTRY_FILE + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_REGISTRY_FILE,
        "registry file limit"
    );
    let mut value: Value = serde_json::from_slice(&bytes)
        .context("decode registry (never discard unreadable metadata)")?;
    let legacy_binding = matches!(value["version"].as_u64(), Some(1 | 2));
    let upgraded = matches!(value["version"].as_u64(), Some(1..=3));
    let predates_chat = matches!(value["version"].as_u64(), Some(1..=4));
    // LEGACY_COMPAT(next-major): one-shot v1 metadata upgrade, not a wire/runtime shim.
    // Window IDs reuse their workspace UUID in a distinct typed identity domain.
    if value["version"] == 1 {
        let registry = value["registry"]
            .as_object_mut()
            .context("invalid legacy registry")?;
        let mut panes = match registry.remove("panes") {
            Some(Value::Array(panes)) => panes,
            _ => bail!("invalid legacy panes"),
        };
        let mut referenced = BTreeSet::new();
        let workspaces = registry
            .get_mut("workspaces")
            .and_then(Value::as_array_mut)
            .context("invalid legacy workspaces")?;
        for workspace in workspaces {
            let id = workspace["id"]
                .as_str()
                .context("invalid legacy workspace id")?
                .to_owned();
            let layout = workspace
                .as_object_mut()
                .context("invalid legacy workspace")?
                .remove("layout")
                .unwrap_or(Value::Null);
            if !layout.is_null() {
                let node = LayoutNode::deserialize(&layout)?;
                fn owned(
                    node: &LayoutNode,
                    panes: &[Value],
                    id: &str,
                    referenced: &mut BTreeSet<String>,
                ) -> bool {
                    match node {
                        LayoutNode::Leaf { pane_id } => {
                            if !panes
                                .iter()
                                .any(|p| p["id"] == *pane_id && p["workspace_id"] == id)
                            {
                                return false;
                            }
                            referenced.insert(pane_id.clone());
                            true
                        }
                        LayoutNode::Graphical { .. } | LayoutNode::Chat { .. } => false,
                        LayoutNode::Split { first, second, .. } => {
                            owned(first, panes, id, referenced)
                                && owned(second, panes, id, referenced)
                        }
                    }
                }
                ensure!(
                    owned(&node, &panes, &id, &mut referenced),
                    "legacy registry has ambiguous foreign-workspace layout ownership; export and repair registry.json before retrying"
                );
            }
            let has_panes = panes
                .iter()
                .any(|p| p["workspace_id"] == id && p["status"] != "exited");
            workspace["windows"] = if has_panes || !layout.is_null() {
                json!([{"id":id,"name":"Window","revision":1,"layout":layout}])
            } else {
                json!([])
            };
        }
        for pane in &mut panes {
            // v1 kept the workspace label on retired, unreferenced receipts.
            if pane["status"] == "exited"
                && pane["id"]
                    .as_str()
                    .is_some_and(|id| !referenced.contains(id))
            {
                pane["workspace_id"] = Value::Null;
            }
            pane["window_id"] = pane["workspace_id"].clone();
        }
        registry.insert("panes".into(), Value::Array(panes));
        value["version"] = json!(STORAGE_VERSION);
    }
    // LEGACY_COMPAT(next-major): schema 2 had no durable authenticated binding.
    // Never promote its optional live harness facts into recovery authority.
    if legacy_binding {
        value["version"] = json!(STORAGE_VERSION);
        value["recoveries"] = json!({});
    }
    // LEGACY_COMPAT(next-major): v3 had initial CWD only. Preserve verified
    // descriptors, but never promote transient foreground observations.
    if upgraded {
        value["version"] = json!(STORAGE_VERSION);
        value["directories"] = json!({});
        value["automatic"] = json!({});
    }
    // LEGACY_COMPAT(next-major): v4 had no chat panes. Add them once; from here
    // on, a workspace without one means that its user closed it.
    if predates_chat {
        value["version"] = json!(STORAGE_VERSION);
    }
    let mut record: Record = serde_json::from_value(value).context("decode registry metadata")?;
    if predates_chat {
        chat::provision_all(&mut record.registry)?;
    }
    ensure!(
        record.registry.graphical_panes.is_empty(),
        "recovery records cannot contain graphical registrations"
    );
    validate_record(&record)?;
    if bytes.len() as u64 > MAX_RECORD {
        check_record_size(&record)?;
    }
    if predates_chat {
        persist(root, &record)?;
    }
    Ok(Some(record))
}
fn durable_record(record: &Record) -> DurableRecord<'_> {
    DurableRecord {
        version: record.version,
        recoveries: &record.recoveries,
        directories: &record.directories,
        automatic: &record.automatic,
        automatic_titles: &record.automatic_titles,
        recovery_titles: &record.recovery_titles,
        channel_participants: &record.channel_participants,
        coordinator_checkpoint: &record.coordinator_checkpoint,
        registry: DurableRegistry {
            revision: record.registry.revision,
            workspaces: graphical::DurableWorkspaces(record),
            panes: DurablePanes(&record.registry.panes),
            chat_panes: graphical::DurableChats(record),
        },
    }
}
/// Limit a record's own content to [`MAX_RECORD`], as before chat panes existed.
fn check_record_size(record: &Record) -> Result<()> {
    if serde_json::to_writer(RecordSize::new(MAX_RECORD), &durable_record(record)).is_ok() {
        return Ok(());
    }
    serde_json::to_writer(RecordSize::new(MAX_REGISTRY_FILE), &durable_record(record))?;
    let mut own = record.clone();
    chat::strip(&mut own.registry);
    serde_json::to_writer(RecordSize::new(MAX_RECORD), &durable_record(&own))?;
    Ok(())
}
/// Bytes left before a serialized record exceeds its limit.
struct RecordSize(u64);
impl RecordSize {
    fn new(limit: u64) -> Self {
        Self(limit)
    }
}
impl Write for RecordSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| std::io::Error::other("registry file limit"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn persist(root: &Path, record: &Record) -> Result<()> {
    persist_with_directory_sync(root, record, |root| File::open(root)?.sync_all())
}
fn persist_with_directory_sync(
    root: &Path,
    record: &Record,
    sync_directory: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(temporary.as_file_mut(), &durable_record(record))?;
    temporary.as_file_mut().flush()?;
    if temporary.as_file().metadata()?.len() > MAX_RECORD {
        check_record_size(record)?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(root.join("registry.json"))?;
    let synced = sync_directory(root);
    if record.coordinator_checkpoint.is_some() {
        synced.context("Coordinator checkpoint durability unknown after replacing registry")?;
    } else {
        synced?;
    }
    Ok(())
}
fn project_title(state: &State, id: &str, title: &mut String) {
    if state.record.automatic_titles.contains(id)
        && let Some(pane) = state.live.get(id)
        && let Some(native) = &pane.shared.published.lock().unwrap().title
    {
        title.clone_from(native);
    }
}
fn registry_snapshot(state: &State) -> RegistrySnapshot {
    let mut registry = state.record.registry.clone();
    for pane in &mut registry.panes {
        project_title(state, &pane.id, &mut pane.title);
    }
    registry
}
/// Build only elementary target revision metadata for a compact control receipt.
/// The native/TUI and explicit full paths still receive the canonical snapshot.
fn response_snapshot(state: &State, origin: Option<&control::ControlOrigin<'_>>) -> Value {
    response_snapshot_target(state, origin, None)
}
fn response_snapshot_target(
    state: &State,
    origin: Option<&control::ControlOrigin<'_>>,
    target: Option<(&str, Option<&str>)>,
) -> Value {
    let Some(origin) =
        origin.filter(|origin| origin.reply == bkpr_protocol::control::ControlReply::Receipt)
    else {
        return json!(registry_snapshot(state));
    };
    let registry = &state.record.registry;
    let (workspace_id, window_id, pane_id) = match &origin.operation {
        Operation::WorkspaceCreate { .. } => (
            registry
                .workspaces
                .last()
                .map(|workspace| workspace.id.as_str()),
            registry
                .workspaces
                .last()
                .and_then(|workspace| workspace.windows.last())
                .map(|window| window.id.as_str()),
            None,
        ),
        Operation::WorkspaceRename { workspace_id, .. }
        | Operation::WorkspaceClose { workspace_id, .. } => {
            (Some(workspace_id.as_str()), None, None)
        }
        Operation::WindowCreate { workspace_id, .. }
        | Operation::ManagedWindowCreate { workspace_id, .. } => (
            Some(workspace_id.as_str()),
            registry
                .workspaces
                .iter()
                .find(|w| &w.id == workspace_id)
                .and_then(|w| w.windows.last())
                .map(|w| w.id.as_str()),
            None,
        ),
        Operation::WindowRename {
            workspace_id,
            window_id,
            ..
        }
        | Operation::WindowClose {
            workspace_id,
            window_id,
            ..
        }
        | Operation::LayoutUpdate {
            workspace_id,
            window_id,
            ..
        }
        | Operation::PaneReopen {
            workspace_id,
            window_id,
            ..
        } => (Some(workspace_id.as_str()), Some(window_id.as_str()), None),
        Operation::PaneSpawn {
            workspace_id,
            window_id,
            ..
        } => (workspace_id.as_deref(), window_id.as_deref(), None),
        Operation::PaneRename { pane_id, .. }
        | Operation::PaneTerminate { pane_id }
        | Operation::PaneForget { pane_id }
        | Operation::PaneResume { pane_id, .. } => (None, None, Some(pane_id.as_str())),
        _ => (None, None, None),
    };
    let (workspace_id, window_id) = target
        .map_or((workspace_id, window_id), |(workspace, window)| {
            (Some(workspace), window)
        });
    let pane = pane_id.and_then(|id| registry.panes.iter().find(|pane| pane.id == id));
    let workspace_id = workspace_id.or_else(|| pane.and_then(|pane| pane.workspace_id.as_deref()));
    let window_id = window_id.or_else(|| pane.and_then(|pane| pane.window_id.as_deref()));
    let workspaces = registry.workspaces.iter().filter(|workspace| Some(workspace.id.as_str()) == workspace_id)
        .map(|workspace| json!({
            "id":workspace.id, "revision":workspace.revision,
            "windows":workspace.windows.iter().filter(|window| Some(window.id.as_str()) == window_id)
                .map(|window| json!({"id":window.id,"revision":window.revision})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>();
    let panes = pane.map(|pane| json!({"id":pane.id,"workspace_id":pane.workspace_id,"window_id":pane.window_id})).into_iter().collect::<Vec<_>>();
    json!({"revision":registry.revision,"workspaces":workspaces,"panes":panes})
}
// Caller owns transaction; no state guard may cross this durability boundary.
fn commit(
    inner: &Inner,
    next: Record,
    publish: impl FnOnce(&mut State),
) -> Result<RegistrySnapshot> {
    commit_projected(inner, next, publish, registry_snapshot)
}
fn commit_projected<T>(
    inner: &Inner,
    mut next: Record,
    publish: impl FnOnce(&mut State),
    response: impl FnOnce(&State) -> T,
) -> Result<T> {
    next.gui_replacements
        .retain(|id, entry| entry.is_placed(&next.registry, id));
    #[cfg(test)]
    {
        let barrier = inner.persist_barrier.lock().unwrap().take();
        if let Some(barrier) = barrier {
            barrier
                .entered
                .send(())
                .context("storage test barrier receiver closed")?;
            barrier
                .resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .context("storage test barrier was not released")?;
        }
    }
    if let Err(error) = persist(&inner.root, &next) {
        let mut state = inner.state.lock().unwrap();
        state.durability_error = Some(format!("{error:#}"));
        inner.changed.notify_all();
        return Err(error);
    }
    let mut state = inner.state.lock().unwrap();
    let workspace_added = next.registry.workspaces.len() > state.record.registry.workspaces.len();
    if !state.record.registry.workspaces.is_empty()
        && next.registry.workspaces.is_empty()
        && !state.closing
    {
        inner
            .session_end
            .store(true, std::sync::atomic::Ordering::Release);
    }
    state.record = next;
    publish(&mut state);
    if workspace_added {
        inner.channels.workspace_added();
    }
    inner.changed.notify_all();
    let _ = inner.project_wake.try_send(());
    inner
        .ci_input_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let _ = inner.ci_wake.try_send(());
    Ok(response(&state))
}

#[cfg(test)]
mod tests;
