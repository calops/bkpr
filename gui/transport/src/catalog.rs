use super::{
    Config, ExecCommand, HostPin, MAX_ACK, MAX_METADATA, NativeClient, SessionFence, SshExec,
    UserIdentity, control_payload, disconnect_ssh, exchange, native_payload, open_exec, prepare,
    prepare_exact_session, prepare_exec, validate_identity,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    HarnessKind, HarnessModel, ManagedHarnessCatalog, ManagedLaunchRejection, Operation,
    PaneSpawnSpec, PaneStatus, RequestFailure, RequestOutcome, Response, SessionInfo, Size,
    SpawnDefaults, remote_wire, valid_session_name,
};
use russh::ChannelMsg;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;

const MAX_LIST_STDOUT: usize = 1024 * 1024;
const MAX_LIST_STDERR: usize = 64 * 1024;
const MAX_DIAGNOSTIC_LINES: usize = 12;
const MAX_SESSIONS: usize = 1024;

/// Pinned SSH confirmed that `bkpr list` closed with a nonzero exit status.
/// The display text contains only the status and a sanitized stderr excerpt bounded by bytes
/// and lines. An ellipsis indicates truncation.
#[derive(Debug)]
pub struct SessionListFailed {
    exit_status: u32,
    diagnostic: String,
}

impl fmt::Display for SessionListFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Bkpr session catalog exited with status {}",
            self.exit_status
        )?;
        if !self.diagnostic.is_empty() {
            write!(f, ":\n{}", self.diagnostic)?;
        }
        Ok(())
    }
}

impl std::error::Error for SessionListFailed {}

/// One named remote session record, without host-local paths.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionEntry {
    /// Exact logical session name.
    pub name: String,
    /// Stable logical identity, including while the session is stopped.
    pub session_id: String,
    /// Whether this session was running when listed.
    pub running: bool,
    /// Live daemon incarnation when running; absent when stopped.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub daemon_id: Option<String>,
}

impl SessionEntry {
    fn validate(&self) -> Result<()> {
        valid_session_name(&self.name)?;
        ensure!(
            self.name.len() <= remote_wire::MAX_SESSION_NAME,
            "remote session name exceeds limit"
        );
        validate_identity(&self.session_id, "session ID")?;
        ensure!(
            self.running == self.daemon_id.is_some(),
            "inconsistent session running state and daemon ID"
        );
        if let Some(daemon_id) = &self.daemon_id {
            validate_identity(daemon_id, "daemon ID")?;
        }
        Ok(())
    }
}

/// Running panes from a single authenticated session registry snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PaneCatalog {
    /// Full native identity, including the runtime instance. Retain this with a
    /// selected pane ID when calling [`watch_existing_with_input`](super::watch_existing_with_input).
    pub session: SessionInfo,
    /// Registry publication order within this exact runtime, for comparing concurrent reads and receipts.
    #[serde(skip_serializing)]
    pub revision: u64,
    /// Workspaces in registry order, including ones with no running panes.
    pub workspaces: Vec<WorkspaceEntry>,
}

/// An owned workspace and its running panes; a workspace name is not an identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkspaceEntry {
    /// Opaque ID of the owning workspace.
    pub workspace_id: String,
    /// Display name of the owning workspace.
    pub workspace_name: String,
    /// Running panes, including unprojected panes, owned by this workspace.
    pub panes: Vec<PaneEntry>,
}

/// One running pane in its owning workspace and window, without scene or process data.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PaneEntry {
    /// Opaque ID of the owning window.
    pub window_id: String,
    /// Display name of the owning window.
    pub window_name: String,
    /// Opaque pane ID for a subsequent exact watch.
    pub pane_id: String,
    /// Effective pane title; presentation only.
    pub title: String,
    /// Observed harness family, not inferred from the title.
    pub harness: Option<bkpr_protocol::HarnessKind>,
    /// Current authenticated managed model observation, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Arc<HarnessModel>>,
    /// State from authenticated program status, when reported.
    pub program_state: Option<String>,
    /// Backend-observed Git repository name and branch, when available.
    pub repository: Option<PaneRepository>,
}

/// Display-only Git metadata from a pane's backend project snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PaneRepository {
    /// Shared Git identity across worktrees.
    pub common_dir: std::path::PathBuf,
    /// Repository display name.
    pub name: String,
    /// Current branch, absent for detached HEAD.
    pub branch: Option<String>,
}

/// Run only the fixed, read-only `bkpr list` over pinned SSH; never start a daemon.
///
/// Uses the pin, identity and Tokio runtime requirements of
/// [`inspect_existing`](super::inspect_existing). The deadline covers the SSH
/// exchange through command completion. Returns rows only after exit status zero
/// and channel closure, and rejects malformed or over-limit output without
/// returning partial rows. A completed nonzero exit returns [`SessionListFailed`].
/// Dropping the future closes its connection.
pub async fn list_existing_sessions(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    deadline: Duration,
) -> Result<Vec<SessionEntry>> {
    let exec = prepare_exec(config, pin, ExecCommand::List)?;
    timeout(deadline, async {
        let SshExec {
            ssh,
            mut channel,
            owned: _owned,
        } = open_exec(config, identity, exec, None).await?;
        channel
            .eof()
            .await
            .context("closing session catalog stdin")?;
        let stdout = collect_exec_output(ExecCommand::List, async || channel.wait().await).await?;
        disconnect_ssh(ssh).await?;
        decode_session_rows(&stdout)
    })
    .await
    .context("foreground SSH session catalog deadline expired")?
}

/// List running, workspace-owned panes in one explicitly selected live session.
///
/// Checks the selected session's stable ID and live daemon ID before registry
/// access, plus `instance` when refreshing a prior result. The result carries
/// the actual runtime identity for the subsequent watch. This reads registry
/// metadata only, without attaching a pane or reading terminal content.
/// The deadline covers connect through detach;
/// timeout, error or cancellation closes the connection without retry.
pub async fn list_existing_panes(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    selected_session: &SessionEntry,
    instance: Option<&str>,
    deadline: Duration,
) -> Result<PaneCatalog> {
    ensure!(selected_session.running, "selected session is not running");
    let daemon_id = selected_session
        .daemon_id
        .as_deref()
        .context("selected session omitted daemon ID")?;
    let prepared = prepare(
        config,
        pin,
        selected_session.name.clone(),
        Some(SessionFence {
            session_id: &selected_session.session_id,
            daemon_id,
            session_instance_id: instance,
        }),
    )?;
    let (session, registry) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            let payload = client
                .request(&Operation::Inspect, MAX_METADATA)
                .await
                .context("reading native pane catalog registry")?;
            project_panes(control_payload(payload)?)
        }),
    )
    .await
    .context("foreground SSH pane catalog deadline expired")??;
    Ok(PaneCatalog {
        session,
        revision: registry.revision,
        workspaces: registry.workspaces,
    })
}

/// List the managed harnesses recognized by this client and available on the selected host.
/// An older daemon, a replaced session or an incomplete reply is an error, not an empty catalog.
pub async fn list_managed_harnesses(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    deadline: Duration,
) -> Result<Vec<HarnessKind>> {
    let prepared = prepare_exact_session(config, pin, session)?;
    let (_, catalog) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            require_managed_launch(&session_info(client).await?)?;
            let payload = client
                .request(&Operation::ManagedHarnesses, MAX_ACK)
                .await?;
            serde_json::from_value::<ManagedHarnessCatalog>(control_payload(payload)?)
                .context("Invalid managed harness catalog")
        }),
    )
    .await
    .context("Timed out checking the host for managed harnesses")??;
    Ok(catalog.managed_harnesses)
}

async fn session_info(client: &mut NativeClient<'_>) -> Result<Value> {
    control_payload(
        client
            .request(&Operation::SessionInfo, MAX_METADATA)
            .await?,
    )
}

fn require_managed_launch(info: &Value) -> Result<()> {
    ensure!(
        info["supports_managed_harnesses"] == true,
        "Update Bkpr on this host to start agents"
    );
    Ok(())
}

/// The outcome of one workspace, shell or managed agent creation attempt.
#[derive(Debug)]
pub enum CreationOutcome {
    /// The exact creation receipt was verified, independent of cleanup.
    Accepted {
        /// Session and running workspaces at creation.
        catalog: PaneCatalog,
        /// The pane in the new window, not inferred from registry order.
        pane_id: String,
    },
    /// The request was not dispatched or the host confirmed it started no process.
    Rejected(String),
    /// Creation may have committed; refresh the exact session before another attempt.
    Unknown(String),
}

/// Create a workspace with its first shell, or a new shell window in an existing workspace.
///
/// The request is sent once to the exact selected session instance. A verified
/// receipt survives errors, deadline expiration and cancellation during cleanup.
/// `cancelled` closes the owned socket; dropping this future forfeits its outcome.
#[allow(clippy::too_many_arguments)]
pub async fn create_shell(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    workspace: Option<&str>,
    name: Option<String>,
    size: Size,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> CreationOutcome {
    create(
        config,
        pin,
        identity,
        session,
        Creation::Shell { workspace, name },
        size,
        deadline,
        cancelled,
    )
    .await
}

/// Start the chosen managed harness in a new window of this exact session and workspace.
/// Never substitutes a shell or retries an ambiguous launch. Await the outcome even after cancellation.
#[allow(clippy::too_many_arguments)]
pub async fn create_agent(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    workspace: &str,
    kind: HarnessKind,
    size: Size,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> CreationOutcome {
    create(
        config,
        pin,
        identity,
        session,
        Creation::Agent { workspace, kind },
        size,
        deadline,
        cancelled,
    )
    .await
}

enum Creation<'a> {
    Shell {
        workspace: Option<&'a str>,
        name: Option<String>,
    },
    Agent {
        workspace: &'a str,
        kind: HarnessKind,
    },
}

async fn workspace_revision(client: &mut NativeClient<'_>, id: &str) -> Result<u64> {
    let current = control_payload(client.request(&Operation::Inspect, MAX_METADATA).await?)?;
    current
        .pointer("/registry/workspaces")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(id)))
        .and_then(|row| row["revision"].as_u64())
        .context("Workspace no longer exists")
}

impl<'a> Creation<'a> {
    async fn operation(
        self,
        client: &mut NativeClient<'_>,
        size: Size,
    ) -> Result<(Operation, Option<&'a str>)> {
        let mut info = session_info(client).await?;
        match self {
            Self::Agent { workspace, kind } => {
                require_managed_launch(&info)?;
                ensure!(kind.is_managed(), "Not a managed harness");
                let operation = Operation::ManagedWindowCreate {
                    workspace_id: workspace.into(),
                    expected_revision: workspace_revision(client, workspace).await?,
                    kind,
                    size,
                };
                Ok((operation, Some(workspace)))
            }
            Self::Shell { workspace, name } => {
                let defaults: SpawnDefaults = serde_json::from_value(
                    info.as_object_mut()
                        .and_then(|object| object.remove("spawn_defaults"))
                        .context("Session has no spawn defaults")?,
                )?;
                let spec = PaneSpawnSpec {
                    argv: defaults.argv,
                    cwd: defaults.cwd,
                    home: defaults.home,
                    isolated_environment: defaults.isolated_environment,
                    size,
                    title: None,
                };
                let operation = match workspace {
                    Some(id) => Operation::WindowCreate {
                        workspace_id: id.into(),
                        expected_revision: workspace_revision(client, id).await?,
                        name,
                        spec,
                    },
                    None => Operation::WorkspaceCreate {
                        name,
                        initial: Some(spec),
                    },
                };
                Ok((operation, workspace))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn create(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    creation: Creation<'_>,
    size: Size,
    deadline: Duration,
    cancelled: impl Future<Output = ()>,
) -> CreationOutcome {
    settle_creation(session, cancelled, async |progress| {
        let prepared = prepare_exact_session(config, pin, session)?;
        timeout(
            deadline,
            exchange(config, identity, prepared, None, async |client, _| {
                let (operation, workspace) = creation.operation(client, size).await?;
                let response = client
                    .request_response(&operation, MAX_METADATA, || {
                        *progress = CreationProgress::Dispatched;
                        Ok(())
                    })
                    .await?;
                finish_creation(
                    progress,
                    response,
                    workspace,
                    matches!(operation, Operation::ManagedWindowCreate { .. }),
                )
            }),
        )
        .await
        .context("foreground SSH creation deadline expired")??;
        Ok(())
    })
    .await
}

enum CreationProgress {
    BeforeDispatch,
    Dispatched,
    Verified(CreatedPane),
}

struct CreatedPane {
    registry: ProjectedRegistry,
    pane_id: String,
}

fn finish_creation(
    progress: &mut CreationProgress,
    response: Response,
    workspace: Option<&str>,
    managed: bool,
) -> Result<()> {
    if !response.ok && response.result.is_none() {
        match &response.failure {
            Some(
                RequestFailure::Busy { .. }
                | RequestFailure::SessionClosing {
                    outcome: RequestOutcome::NotDispatched,
                },
            ) => *progress = CreationProgress::BeforeDispatch,
            Some(RequestFailure::ManagedLaunchRejected { reason }) if managed => {
                *progress = CreationProgress::BeforeDispatch;
                bail!(match reason {
                    ManagedLaunchRejection::HarnessUnavailable =>
                        "This harness is no longer available on the host",
                    ManagedLaunchRejection::WorkspaceChanged =>
                        "The workspace is busy, changed or no longer available. Check it before trying again.",
                    ManagedLaunchRejection::NotStarted => "The host could not start this agent",
                });
            }
            _ => {}
        }
    }
    let created = control_payload(native_payload(response)?)?;
    *progress = CreationProgress::Verified(creation_receipt(created, workspace)?);
    Ok(())
}

async fn settle_creation(
    session: &SessionInfo,
    cancelled: impl Future<Output = ()>,
    exchange: impl AsyncFnOnce(&mut CreationProgress) -> Result<()>,
) -> CreationOutcome {
    let mut progress = CreationProgress::BeforeDispatch;
    let result = tokio::select! {
        biased;
        _ = cancelled => Err(anyhow::anyhow!("foreground SSH creation cancelled")),
        result = exchange(&mut progress) => result,
    };
    match progress {
        CreationProgress::Verified(created) => CreationOutcome::Accepted {
            catalog: PaneCatalog {
                session: session.clone(),
                revision: created.registry.revision,
                workspaces: created.registry.workspaces,
            },
            pane_id: created.pane_id,
        },
        CreationProgress::BeforeDispatch => CreationOutcome::Rejected(format!(
            "{:#}",
            result.expect_err("the creation exchange ended without a receipt")
        )),
        CreationProgress::Dispatched => CreationOutcome::Unknown(format!(
            "{:#}",
            result.expect_err("the creation exchange ended without a receipt")
        )),
    }
}

fn creation_receipt(value: Value, workspace: Option<&str>) -> Result<CreatedPane> {
    #[derive(Deserialize)]
    struct Receipt {
        workspace_id: String,
        window_id: String,
        pane_id: String,
        registry: RegistryMetadata,
    }
    let receipt: Receipt =
        serde_json::from_value(value).context("decoding the native creation receipt")?;
    let registry = project_registry(receipt.registry)?;
    ensure!(
        workspace.is_none_or(|id| id == receipt.workspace_id.as_str())
            && registry.workspaces.iter().any(|entry| {
                entry.workspace_id == receipt.workspace_id
                    && entry.panes.iter().any(|entry| {
                        entry.window_id == receipt.window_id && entry.pane_id == receipt.pane_id
                    })
            }),
        "Creation receipt did not confirm the requested pane owner"
    );
    Ok(CreatedPane {
        registry,
        pane_id: receipt.pane_id,
    })
}

pub(super) async fn collect_exec_output(
    kind: ExecCommand,
    mut next: impl AsyncFnMut() -> Option<ChannelMsg>,
) -> Result<Vec<u8>> {
    let label = kind.label();
    let mut stdout = Vec::new();
    let mut stderr_len = 0;
    let mut list_diagnostic = Vec::new();
    let mut eof = false;
    let mut exit = None;
    loop {
        match next().await {
            Some(ChannelMsg::Data { data }) if !eof => {
                let size = stdout.len() + data.len();
                ensure!(size <= MAX_LIST_STDOUT, "{label} stdout exceeds limit");
                if size > stdout.capacity() {
                    let capacity = size.max(stdout.capacity() * 2).min(MAX_LIST_STDOUT);
                    stdout.try_reserve_exact(capacity - stdout.len())?;
                }
                stdout.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExtendedData { ext: 1, data }) if !eof => {
                stderr_len += data.len();
                ensure!(
                    stderr_len <= MAX_LIST_STDERR,
                    "{label} stderr exceeds limit"
                );
                // Notification output can carry push secrets.
                if matches!(kind, ExecCommand::List) {
                    let remaining = remote_wire::MAX_FAILURE - list_diagnostic.len();
                    list_diagnostic.extend_from_slice(&data[..data.len().min(remaining)]);
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) if exit.is_none() => {
                if exit_status != 0 && !matches!(kind, ExecCommand::List) {
                    return Err(anyhow::Error::new(super::ExecExit(exit_status))
                        .context(format!("Bkpr {label} exited with status {exit_status}")));
                }
                exit = Some(exit_status);
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                bail!("Bkpr {label} terminated by a signal")
            }
            Some(ChannelMsg::Eof) if !eof => eof = true,
            Some(ChannelMsg::WindowAdjusted { .. }) => {}
            // Exit status can precede the final data. Drain in channel order,
            // including queued stdout and stderr, before using the result.
            Some(ChannelMsg::Close) => {
                let exit_status =
                    exit.with_context(|| format!("SSH channel closed before {label} exit status"))?;
                if exit_status == 0 {
                    return Ok(stdout);
                }
                return Err(SessionListFailed {
                    exit_status,
                    diagnostic: session_list_diagnostic(&list_diagnostic, stderr_len),
                }
                .into());
            }
            None => bail!("SSH channel lost before {label} completion"),
            Some(message) => bail!(
                "unexpected SSH {label} message: {:?}",
                std::mem::discriminant(&message)
            ),
        }
    }
}

fn session_list_diagnostic(stderr: &[u8], stderr_len: usize) -> String {
    let mut truncated = stderr_len > stderr.len();
    let stderr = String::from_utf8_lossy(stderr);
    let mut diagnostic = String::new();
    let mut lines = 1;
    for ch in stderr.trim().chars() {
        let ch = match ch {
            '\u{2028}' | '\u{2029}' => '\n',
            _ => ch,
        };
        if (ch.is_control() && !matches!(ch, '\n' | '\t'))
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            continue;
        }
        if ch == '\n' {
            lines += 1;
        }
        if lines > MAX_DIAGNOSTIC_LINES
            || diagnostic.len() + ch.len_utf8() > remote_wire::MAX_FAILURE
        {
            truncated = true;
            break;
        }
        diagnostic.push(ch);
    }
    if truncated {
        while diagnostic.len() + '…'.len_utf8() > remote_wire::MAX_FAILURE {
            diagnostic.pop();
        }
        diagnostic.truncate(diagnostic.trim_end().len());
        diagnostic.push('…');
    }
    diagnostic
}

fn decode_session_rows(stdout: &[u8]) -> Result<Vec<SessionEntry>> {
    struct Row;

    impl<'de> DeserializeSeed<'de> for Row {
        type Value = SessionEntry;

        fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
            decoder.deserialize_map(self)
        }
    }

    impl<'de> Visitor<'de> for Row {
        type Value = SessionEntry;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a Bkpr session record object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            SessionEntry::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    struct Rows;

    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<SessionEntry>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an array of Bkpr session records")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while rows.len() < MAX_SESSIONS {
                let Some(row) = seq.next_element_seed(Row)? else {
                    return Ok(rows);
                };
                row.validate().map_err(de::Error::custom)?;
                rows.push(row);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("session catalog row limit exceeded"));
            }
            Ok(rows)
        }
    }

    let mut decoder = serde_json::Deserializer::from_slice(stdout);
    let rows = decoder
        .deserialize_seq(Rows)
        .context("decoding Bkpr session catalog")?;
    decoder
        .end()
        .context("trailing data in Bkpr session catalog")?;
    let mut names = HashSet::with_capacity(rows.len());
    let mut ids = HashSet::with_capacity(rows.len());
    for row in &rows {
        ensure!(
            names.insert(row.name.as_str()) && ids.insert(row.session_id.as_str()),
            "duplicate session name or ID in catalog"
        );
    }
    Ok(rows)
}

#[derive(Deserialize)]
struct RegistryReply {
    registry: RegistryMetadata,
}

#[derive(Deserialize)]
struct RegistryMetadata {
    revision: u64,
    workspaces: Vec<WorkspaceMetadata>,
    panes: Vec<PaneMetadata>,
}

#[derive(Deserialize)]
struct WorkspaceMetadata {
    id: String,
    name: String,
    windows: Vec<WindowMetadata>,
}

#[derive(Deserialize)]
struct WindowMetadata {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct PaneMetadata {
    id: String,
    title: String,
    status: PaneStatus,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    workspace_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    window_id: Option<String>,
    harness: Option<HarnessMetadata>,
    harness_status: Option<StatusMetadata>,
    project: Option<ProjectMetadata>,
}

#[derive(Deserialize)]
struct HarnessMetadata {
    kind: HarnessKind,
    managed: Option<ManagedHarnessMetadata>,
}

#[derive(Deserialize)]
struct ManagedHarnessMetadata {
    model: Option<Arc<HarnessModel>>,
}

#[derive(Deserialize)]
struct StatusMetadata {
    state: String,
}

#[derive(Deserialize)]
struct ProjectMetadata {
    repository: Option<RepositoryMetadata>,
}

#[derive(Deserialize)]
struct RepositoryMetadata {
    #[serde(with = "bkpr_protocol::path_wire")]
    common_dir: std::path::PathBuf,
    name: String,
    branch: Option<String>,
}

struct ProjectedRegistry {
    revision: u64,
    workspaces: Vec<WorkspaceEntry>,
}

fn project_panes(value: Value) -> Result<ProjectedRegistry> {
    let reply: RegistryReply =
        serde_json::from_value(value).context("decoding native pane catalog registry")?;
    project_registry(reply.registry)
}

fn project_registry(
    RegistryMetadata {
        revision,
        workspaces,
        panes,
    }: RegistryMetadata,
) -> Result<ProjectedRegistry> {
    let mut workspace_ids = HashSet::with_capacity(workspaces.len());
    for workspace in &workspaces {
        validate_identity(&workspace.id, "workspace ID")?;
        ensure!(
            workspace_ids.insert(workspace.id.as_str()),
            "duplicate workspace ID"
        );
    }
    let mut result = Vec::with_capacity(workspaces.len());
    let mut windows = HashMap::new();
    for (index, workspace) in workspaces.into_iter().enumerate() {
        for window in workspace.windows {
            validate_identity(&window.id, "window ID")?;
            ensure!(
                windows.insert(window.id, (index, window.name)).is_none(),
                "duplicate window ID"
            );
        }
        result.push(WorkspaceEntry {
            workspace_id: workspace.id,
            workspace_name: workspace.name,
            panes: Vec::new(),
        });
    }
    let mut pane_ids = HashSet::with_capacity(panes.len());
    for pane in &panes {
        validate_identity(&pane.id, "pane ID")?;
        ensure!(pane_ids.insert(pane.id.as_str()), "duplicate pane ID");
    }
    for pane in panes {
        if pane.status != PaneStatus::Running {
            continue;
        }
        match (pane.workspace_id, pane.window_id) {
            (None, None) => {}
            (Some(workspace_id), Some(window_id)) => {
                let (index, name) = windows
                    .get(&window_id)
                    .filter(|(index, _)| result[*index].workspace_id == workspace_id)
                    .context("running pane has no matching registry owner")?;
                let (harness, model) = pane.harness.map_or((None, None), |harness| {
                    let model = harness.managed.and_then(|managed| managed.model);
                    (Some(harness.kind), model)
                });
                result[*index].panes.push(PaneEntry {
                    window_id,
                    window_name: name.clone(),
                    pane_id: pane.id,
                    title: pane.title,
                    harness,
                    model,
                    program_state: pane.harness_status.map(|status| status.state),
                    repository: pane
                        .project
                        .and_then(|project| project.repository)
                        .map(|repo| PaneRepository {
                            common_dir: repo.common_dir,
                            name: repo.name,
                            branch: repo.branch,
                        }),
                });
            }
            _ => bail!("running pane has incomplete registry ownership"),
        }
    }
    Ok(ProjectedRegistry {
        revision,
        workspaces: result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn data(data: &'static [u8]) -> ChannelMsg {
        ChannelMsg::Data { data: data.into() }
    }

    #[tokio::test]
    async fn catalog_drains_output_queued_after_exit_status() {
        let mut messages = [
            data(b"["),
            ChannelMsg::ExitStatus { exit_status: 0 },
            data(b"]\n"),
            ChannelMsg::Eof,
            ChannelMsg::Close,
        ]
        .into_iter();
        let stdout = collect_exec_output(ExecCommand::List, async || messages.next())
            .await
            .unwrap();
        assert!(decode_session_rows(&stdout).unwrap().is_empty());
    }

    #[tokio::test]
    async fn incomplete_catalog_is_not_a_completed_refusal() {
        for (ending, expected) in [
            (
                vec![ChannelMsg::ExitStatus { exit_status: 2 }],
                "SSH channel lost before session catalog completion",
            ),
            (
                vec![ChannelMsg::Eof, ChannelMsg::Close],
                "SSH channel closed before session catalog exit status",
            ),
            (
                vec![ChannelMsg::Eof],
                "SSH channel lost before session catalog completion",
            ),
            (
                vec![ChannelMsg::ExitStatus { exit_status: 0 }],
                "SSH channel lost before session catalog completion",
            ),
        ] {
            let mut messages = std::iter::once(data(b"[]")).chain(ending);
            let error = collect_exec_output(ExecCommand::List, async || messages.next())
                .await
                .unwrap_err();
            assert!(!error.is::<SessionListFailed>());
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn completed_refusal_uses_safe_stderr_after_exit_but_not_stdout() {
        let mut messages = [
            data(
                br#"[{"name":"unpublished","session_id":"one","running":false,"daemon_id":null}]"#,
            ),
            ChannelMsg::ExitStatus { exit_status: 7 },
            ChannelMsg::ExtendedData {
                ext: 1,
                data: "\u{1b}Cannot list sessions\u{202e}\r\nCheck the daemon."
                    .as_bytes()
                    .into(),
            },
            ChannelMsg::Eof,
            ChannelMsg::Close,
        ]
        .into_iter();
        let error = collect_exec_output(ExecCommand::List, async || messages.next())
            .await
            .unwrap_err();
        assert!(error.is::<SessionListFailed>());
        assert_eq!(
            error.to_string(),
            "Bkpr session catalog exited with status 7:\nCannot list sessions\nCheck the daemon."
        );
    }

    #[tokio::test]
    async fn refusal_diagnostic_is_byte_bounded_even_for_invalid_utf8() {
        let mut bytes = vec![b'x'; 30];
        bytes.extend(std::iter::repeat_n(0xff, 2 * remote_wire::MAX_FAILURE));
        let mut messages = [
            ChannelMsg::ExtendedData {
                ext: 1,
                data: bytes.into(),
            },
            ChannelMsg::ExitStatus { exit_status: 1 },
            ChannelMsg::Close,
        ]
        .into_iter();
        let error = collect_exec_output(ExecCommand::List, async || messages.next())
            .await
            .unwrap_err();
        let diagnostic = &error
            .downcast_ref::<SessionListFailed>()
            .unwrap()
            .diagnostic;
        assert!(diagnostic.starts_with("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\u{fffd}"));
        assert!(
            (remote_wire::MAX_FAILURE - 2..=remote_wire::MAX_FAILURE).contains(&diagnostic.len())
        );
    }

    #[tokio::test]
    async fn a_line_heavy_refusal_keeps_the_start_and_marks_truncation() {
        let stderr = format!("Refused{}", "\u{2028}More detail\nContinuation".repeat(80));
        let mut messages = [
            ChannelMsg::ExitStatus { exit_status: 7 },
            ChannelMsg::ExtendedData {
                ext: 1,
                data: stderr.into_bytes().into(),
            },
            ChannelMsg::Close,
        ]
        .into_iter();
        let error = collect_exec_output(ExecCommand::List, async || messages.next())
            .await
            .unwrap_err();
        let displayed = error.to_string();
        assert!(displayed.contains("status 7:\nRefused\nMore detail"));
        assert!(displayed.lines().count() <= MAX_DIAGNOSTIC_LINES + 1);
        assert!(displayed.ends_with('…'));
    }

    #[tokio::test]
    async fn notification_exit_keeps_its_status_and_never_exposes_streams() {
        let mut messages = [
            data(b"secret endpoint"),
            ChannelMsg::ExtendedData {
                ext: 1,
                data: b"secret token".as_slice().into(),
            },
            ChannelMsg::ExitStatus { exit_status: 2 },
            ChannelMsg::ExtendedData {
                ext: 1,
                data: b"secret key".as_slice().into(),
            },
            ChannelMsg::Close,
        ]
        .into_iter();
        let error = collect_exec_output(ExecCommand::Notifications, async || messages.next())
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<super::super::ExecExit>().unwrap().0, 2);
        assert_eq!(
            format!("{error:#}"),
            "Bkpr notification helper exited with status 2: SSH exec exited with status 2"
        );
    }

    #[tokio::test]
    async fn catalog_limits_both_streams_even_after_exit_status() {
        for (at_limit, extra, expected) in [
            (
                ChannelMsg::Data {
                    data: vec![b' '; MAX_LIST_STDOUT].into(),
                },
                data(b" "),
                "session catalog stdout exceeds limit",
            ),
            (
                ChannelMsg::ExtendedData {
                    ext: 1,
                    data: vec![b' '; MAX_LIST_STDERR].into(),
                },
                ChannelMsg::ExtendedData {
                    ext: 1,
                    data: b" ".as_slice().into(),
                },
                "session catalog stderr exceeds limit",
            ),
        ] {
            let mut messages = [
                at_limit,
                ChannelMsg::ExitStatus { exit_status: 0 },
                extra,
                ChannelMsg::Close,
            ]
            .into_iter();
            let error = collect_exec_output(ExecCommand::List, async || messages.next())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn session_catalog_projects_only_complete_unambiguous_rows() {
        let rows = decode_session_rows(
            br#"[
            {"name":"live","session_id":"one","running":true,"daemon_id":"incarnation",
             "socket":{"path_bytes":"opaque"},"state_root":"/host/private/live"},
            {"name":"saved","session_id":"two","running":false,"daemon_id":null}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            json!([
                {"name":"live","session_id":"one","running":true,"daemon_id":"incarnation"},
                {"name":"saved","session_id":"two","running":false,"daemon_id":null}
            ])
        );
        for invalid in [
            "{}",
            "[]\n[]",
            r#"[["running","id",true,"daemon"]]"#,
            r#"[{"name":"bad\nname","session_id":"id","running":false,"daemon_id":null}]"#,
            r#"[{"name":"stopped","session_id":"id","running":false}]"#,
            r#"[{"name":"stopped","session_id":"id","running":false,"daemon_id":"unexpected"}]"#,
            r#"[{"name":"running","session_id":"id","running":true,"daemon_id":null}]"#,
            r#"[{"name":"running","session_id":"","running":true,"daemon_id":"daemon"}]"#,
            r#"[{"name":"running","session_id":"id","running":true,"daemon_id":"\u0000"}]"#,
            r#"[{"name":"same","session_id":"id","running":false,"daemon_id":null},
                {"name":"same","session_id":"other","running":false,"daemon_id":null}]"#,
            r#"[{"name":"one","session_id":"same","running":false,"daemon_id":null},
                {"name":"other","session_id":"same","running":false,"daemon_id":null}]"#,
        ] {
            assert!(
                decode_session_rows(invalid.as_bytes()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn session_row_limit_is_enforced_during_decode() {
        let rows: Vec<_> = (0..=MAX_SESSIONS)
            .map(|n| {
                json!({"name": n.to_string(), "session_id": n.to_string(),
                "running": false, "daemon_id": null})
            })
            .collect();
        let max = serde_json::to_vec(&rows[..MAX_SESSIONS]).unwrap();
        assert_eq!(decode_session_rows(&max).unwrap().len(), MAX_SESSIONS);
        let oversized = serde_json::to_vec(&rows).unwrap();
        let error = decode_session_rows(&oversized).unwrap_err();
        assert!(error.chain().any(|cause| {
            cause
                .to_string()
                .contains("session catalog row limit exceeded")
        }));
    }

    fn registry() -> Value {
        json!({"registry": {
            "revision": 7,
            "workspaces": [
                {"id": "workspace-a", "name": "Same name", "windows": [
                    {"id": "window-a", "name": "Terminal", "layout": null}
                ]},
                {"id": "workspace-b", "name": "Same name", "windows": [
                    {"id": "window-b", "name": "Terminal", "layout": null}
                ]}
            ],
            "panes": [
                {"id": "running", "title": "Tab", "status": "running",
                 "workspace_id": "workspace-b", "window_id": "window-b", "cwd": "/remote",
                 "harness": {"kind":"claude"}, "harness_status":{"state":"blocked"},
                 "project":{"repository":{"name":"Sample", "branch":"topic", "common_dir":"/remote/.git"}}},
                {"id": "stopped", "title": "Tab", "status": "stopped",
                 "workspace_id": "workspace-b", "window_id": "window-b"},
                {"id": "exited", "title": "Tab", "status": "exited",
                 "workspace_id": "workspace-b", "window_id": "window-b"},
                {"id": "admin", "title": "Tab", "status": "running",
                 "workspace_id": null, "window_id": null}
            ]
        }})
    }

    fn created_window() -> Value {
        let mut receipt = registry();
        receipt["workspace_id"] = json!("workspace-b");
        receipt["window_id"] = json!("window-b");
        receipt["pane_id"] = json!("running");
        receipt
    }

    #[test]
    fn creation_receipt_requires_the_exact_workspace_window_and_pane() {
        assert!(creation_receipt(created_window(), Some("workspace-b")).is_ok());
        assert!(creation_receipt(created_window(), Some("workspace-a")).is_err());
        for (field, wrong) in [
            ("workspace_id", "workspace-a"),
            ("window_id", "window-a"),
            ("pane_id", "exited"),
        ] {
            let mut receipt = created_window();
            receipt[field] = json!(wrong);
            assert!(creation_receipt(receipt, None).is_err());
        }
    }

    fn exact_session() -> SessionInfo {
        SessionInfo {
            name: "live".into(),
            session_id: "session".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        }
    }

    #[tokio::test]
    async fn verified_creation_survives_failed_or_cancelled_cleanup() {
        let session = exact_session();
        for cancel in [false, true] {
            let (stop, cancelled) = tokio::sync::oneshot::channel();
            let outcome = settle_creation(
                &session,
                async {
                    let _ = cancelled.await;
                },
                async |progress| {
                    *progress = CreationProgress::Verified(creation_receipt(
                        created_window(),
                        Some("workspace-b"),
                    )?);
                    if cancel {
                        stop.send(()).unwrap();
                        std::future::pending().await
                    } else {
                        bail!("could not detach")
                    }
                },
            )
            .await;
            let CreationOutcome::Accepted { catalog, pane_id } = outcome else {
                panic!("verified creation was lost: {outcome:?}");
            };
            assert_eq!(pane_id, "running");
            assert_eq!(catalog.session, session);
            assert_eq!(catalog.revision, 7);
            assert_eq!(catalog.workspaces[1].panes[0].pane_id, "running");
        }
    }

    #[tokio::test]
    async fn only_an_unambiguous_managed_refusal_rules_out_a_launch() {
        let session = exact_session();
        for (managed, contradictory, rejected) in [
            (true, false, true),
            (true, true, false),
            (false, false, false),
        ] {
            let outcome = settle_creation(&session, std::future::pending(), async |progress| {
                *progress = CreationProgress::Dispatched;
                let response = Response {
                    version: bkpr_protocol::PROTOCOL_VERSION,
                    ok: false,
                    result: contradictory
                        .then(|| bkpr_protocol::Payload::Control(created_window())),
                    error: None,
                    failure: Some(RequestFailure::ManagedLaunchRejected {
                        reason: ManagedLaunchRejection::HarnessUnavailable,
                    }),
                };
                finish_creation(progress, response, Some("workspace-b"), managed)
            })
            .await;
            if rejected {
                assert!(
                    matches!(outcome, CreationOutcome::Rejected(message) if message.contains("no longer available"))
                );
            } else {
                assert!(matches!(outcome, CreationOutcome::Unknown(_)));
            }
        }
    }

    #[tokio::test]
    async fn cancelled_creation_is_unknown_only_if_dispatch_could_have_begun() {
        let session = exact_session();
        assert!(matches!(
            settle_creation(&session, async {}, async |_| panic!("already cancelled")).await,
            CreationOutcome::Rejected(_)
        ));
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        assert!(matches!(
            settle_creation(
                &session,
                async { cancelled.await.unwrap() },
                async |progress| {
                    *progress = CreationProgress::Dispatched;
                    stop.send(()).unwrap();
                    std::future::pending().await
                },
            )
            .await,
            CreationOutcome::Unknown(_)
        ));
    }

    #[test]
    fn pane_catalog_uses_stable_ownership_and_only_running_owned_panes() {
        let projected = project_panes(registry()).unwrap();
        assert_eq!(projected.revision, 7);
        assert_eq!(
            serde_json::to_value(projected.workspaces).unwrap(),
            json!([{"workspace_id":"workspace-a","workspace_name":"Same name","panes":[]},
                {"workspace_id":"workspace-b","workspace_name":"Same name",
                 "panes":[{"window_id":"window-b","window_name":"Terminal","pane_id":"running","title":"Tab",
                           "harness":"claude", "program_state":"blocked",
                           "repository":{"name":"Sample","branch":"topic","common_dir":"/remote/.git"}}]}])
        );
        let mut with_model = registry();
        let model = json!({"kind":"selected","id":"provider/native-id","label":"Display name"});
        with_model["registry"]["panes"][0]["harness"]["managed"] = json!({"model": &model});
        let projected = project_panes(with_model).unwrap();
        let pane = &projected.workspaces[1].panes[0];
        assert_eq!(serde_json::to_value(&pane.model).unwrap(), model);
        let mut changed_owner = registry();
        changed_owner["registry"]["panes"][0]["workspace_id"] = json!("workspace-a");
        assert!(project_panes(changed_owner).is_err());
        let mut incomplete = registry();
        incomplete["registry"]["panes"][0]["window_id"] = Value::Null;
        assert!(project_panes(incomplete).is_err());
        let mut duplicate = registry();
        duplicate["registry"]["panes"][1]["id"] = json!("running");
        assert!(project_panes(duplicate).is_err());
    }
}
