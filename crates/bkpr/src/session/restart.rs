//! `bkpr daemon restart`: replace the host process and reopen exactly the
//! sessions it was running, through ordinary cold-open restoration.
use super::administration;
use super::*;
use bkpr_protocol::{PaneStatus, RegistrySnapshot};

/// Bound for the old host's orderly drain, reply and process exit.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const INTENT_LIMIT: u64 = 4 * 1024 * 1024;
const INTENT_VERSION: u32 = 1;

/// Restoration intent for one session that was running before the restart.
///
/// Holds identity, owned pane IDs and the session's directory defaults only:
/// never argv, tokens, terminal contents or launch authority.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingSession {
    name: String,
    session_id: String,
    /// Owned pane IDs observed before shutdown; `None` if the old host could not report them.
    panes: Option<Vec<String>>,
    /// The session's previous default directories, if the old host reported them.
    directories: Option<SessionDirectories>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionDirectories {
    #[serde(with = "bkpr_protocol::path_wire")]
    cwd: PathBuf,
    #[serde(with = "bkpr_protocol::path_wire")]
    home: PathBuf,
    isolated_environment: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Intent {
    version: u32,
    /// Host incarnation whose running sessions this intent captured.
    previous_daemon_id: String,
    sessions: Vec<PendingSession>,
}

/// Caller-selected replacement executable and current pane configuration.
pub struct RestartOptions<'a> {
    /// Explicit daemon executable; otherwise the invoking `bkpr`'s sibling `bkprd`.
    pub binary: Option<&'a Path>,
    /// Current shell command and fallback directories for reopened sessions.
    pub defaults: &'a SpawnDefaults,
    /// Explicit `--cwd` replaces every session's previous default directory.
    pub override_cwd: bool,
    /// Explicit `--home` replaces every session's previous HOME and isolation.
    pub override_home: bool,
}

/// Outcome of one restart.
pub struct RestartReceipt {
    /// JSON receipt: old/new host identities, reopened sessions and failures.
    pub report: serde_json::Value,
    /// False when any captured session or owned pane did not come back running.
    pub success: bool,
}

fn intent_path(host: &HostPaths) -> PathBuf {
    host.state_root.join(bkpr_protocol::RESTART_INTENT_FILE)
}

fn read_intent(host: &HostPaths) -> Result<Option<Intent>> {
    if !private_directory(&host.state_root, false)? {
        return Ok(None);
    }
    let file = match private_file(&intent_path(host), false) {
        Ok(file) => file,
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(INTENT_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= INTENT_LIMIT,
        "restart intent exceeds limit"
    );
    let intent: Intent = serde_json::from_slice(&bytes).context("decoding restart intent")?;
    ensure!(
        intent.version == INTENT_VERSION,
        "unsupported restart intent version"
    );
    for session in &intent.sessions {
        validate_name(&session.name)?;
    }
    Ok(Some(intent))
}

/// Durably replace the intent: private tempfile, fsync, rename, directory fsync.
fn write_intent(host: &HostPaths, intent: &Intent) -> Result<()> {
    private_directory(&host.state_root, true)?;
    let mut file = tempfile::Builder::new()
        .prefix(".restart-intent")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(&host.state_root)?;
    serde_json::to_writer(&mut file, intent)?;
    file.as_file().sync_all()?;
    file.persist(intent_path(host))?;
    File::open(&host.state_root)?.sync_all()?;
    Ok(())
}

fn remove_intent(host: &HostPaths) -> Result<()> {
    match std::fs::remove_file(intent_path(host)) {
        Ok(()) => Ok(File::open(&host.state_root)?.sync_all()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("removing restart intent"),
    }
}

/// Every stored session that `daemon_id` is serving now, identified through
/// version-independent administration so an older host can be replaced.
fn running_sessions(
    roots: &Roots,
    daemon_id: &str,
    warnings: &mut Vec<String>,
) -> Result<Vec<PendingSession>> {
    let mut running = Vec::new();
    for (stored, paths) in roots.stored()? {
        let observed = match administration::observe(&paths.socket, "session") {
            Ok(observed) => observed,
            Err(error) if unavailable(&error) => continue,
            Err(error) => {
                return Err(error.context(format!(
                    "cannot identify session {:?}; nothing was stopped",
                    stored.name
                )));
            }
        };
        let (session_id, owner) = administration::session_identity(&observed)?;
        ensure!(
            session_id == stored.session_id && owner == daemon_id,
            "session {:?} is served by another identity; nothing was stopped",
            stored.name
        );
        let (panes, directories) = match describe(&paths)? {
            Some(description) => description,
            None => {
                warnings.push(format!(
                    "session {:?}: the old host cannot describe it natively; restoring with current defaults",
                    stored.name
                ));
                (None, None)
            }
        };
        running.push(PendingSession {
            name: stored.name,
            session_id,
            panes,
            directories,
        });
    }
    Ok(running)
}

fn inspect_registry(socket: &Path) -> Result<RegistrySnapshot> {
    Ok(serde_json::from_value(
        transport::checked(socket, Operation::Inspect)?["registry"].take(),
    )?)
}

/// Panes placed in a workspace window: the ones cold restoration reopens.
fn owned_panes(registry: &RegistrySnapshot) -> impl Iterator<Item = &bkpr_protocol::PaneInfo> {
    registry
        .panes
        .iter()
        .filter(|pane| pane.workspace_id.is_some() && pane.window_id.is_some())
}

/// Owned pane IDs and default directories of a live session. `None` means the
/// old host does not speak this client's native family; once it answers
/// `SessionInfo`, any later failure aborts the restart before shutdown.
#[allow(clippy::type_complexity)]
fn describe(
    paths: &LocalPaths,
) -> Result<Option<(Option<Vec<String>>, Option<SessionDirectories>)>> {
    let Ok(mut info) = transport::checked(&paths.socket, Operation::SessionInfo) else {
        return Ok(None);
    };
    let directories = serde_json::from_value::<Option<SpawnDefaults>>(
        info["spawn_defaults"].take(),
    )?
    .map(|defaults| SessionDirectories {
        cwd: defaults.cwd,
        home: defaults.home,
        isolated_environment: defaults.isolated_environment,
    });
    let registry = inspect_registry(&paths.socket)?;
    let panes = owned_panes(&registry).map(|pane| pane.id.clone()).collect();
    Ok(Some((Some(panes), directories)))
}

/// Merge a retried intent with the live set, keeping each session once.
fn merge(mut sessions: Vec<PendingSession>, carried: Vec<PendingSession>) -> Vec<PendingSession> {
    for session in carried {
        if !sessions.iter().any(|live| live.name == session.name) {
            sessions.push(session);
        }
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    sessions
}

/// Wait until the old host releases its exclusive lease, i.e. its process has exited.
fn wait_for_release(host: &HostPaths, deadline: std::time::Instant) -> Result<()> {
    let path = host.state_root.join(bkpr_protocol::HOST_LEASE_FILE);
    let mut retry = Duration::from_millis(10);
    loop {
        let file = match private_file(&path, false) {
            Ok(file) => file,
            Err(error) if unavailable(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        match file.try_lock_exclusive() {
            Ok(()) => {
                FileExt::unlock(&file)?;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("checking the old host lease"),
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "the old host did not exit within {}s",
            SHUTDOWN_TIMEOUT.as_secs()
        );
        // flock has no pollable release notification; back off while the host drains.
        std::thread::sleep(retry);
        retry = (retry * 2).min(Duration::from_millis(200));
    }
}

fn restore_size() -> Size {
    Size {
        cols: 100,
        rows: 30,
        cell_width: 8,
        cell_height: 16,
    }
}

/// Gracefully replace the selected host with the current `bkprd` and reopen
/// exactly the sessions that it was running.
///
/// Without a running host, only an interrupted restart's retained intent is
/// resumed. Refusals before shutdown leave the host and sessions unchanged.
pub fn restart(host: &HostPaths, options: &RestartOptions<'_>) -> Result<RestartReceipt> {
    let roots = Roots::of_host(host)?;
    let launch = SessionLaunch::Local {
        binary: options.binary,
        defaults: options.defaults,
    };
    // Resolve the replacement before stopping anything.
    let server = server_executable(launch)?;
    let metadata = std::fs::metadata(&server)
        .with_context(|| format!("replacement daemon {} is unavailable", server.display()))?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "replacement daemon {} is not an executable file",
        server.display()
    );
    let cancellation = CancellationToken::new();
    let runtime = startup_runtime()?;
    let retained = read_intent(host)?;
    let live = match administration::host_identity(&host.socket) {
        Ok(id) => Some(id),
        Err(error) if unavailable(&error) => None,
        Err(error) => return Err(error.context("cannot identify the selected host daemon")),
    };
    if live.is_none() && retained.is_none() {
        bail!(
            "no host daemon is running at {}; nothing to restart",
            host.socket.display()
        );
    }
    let mut warnings = Vec::new();
    let lock = lock_bootstrap(host, &runtime, &cancellation)?;
    // Any host start without `--restart` discards the intent under its host
    // lease, so a retained intent always belongs to the live or last restart.
    let (previous, sessions, resumed) = match live {
        None => {
            let intent = retained.context("restart intent disappeared")?;
            ensure!(
                administration::host_identity(&host.socket).is_err_and(|error| unavailable(&error)),
                "a host daemon started concurrently; rerun bkpr daemon restart"
            );
            (intent.previous_daemon_id, intent.sessions, true)
        }
        Some(daemon_id) => {
            let resumed = retained.is_some();
            // Capture before pinning the stop connection, whose first request is time-bounded.
            let sessions = merge(
                running_sessions(&roots, &daemon_id, &mut warnings)?,
                retained.map(|intent| intent.sessions).unwrap_or_default(),
            );
            write_intent(
                host,
                &Intent {
                    version: INTENT_VERSION,
                    previous_daemon_id: daemon_id.clone(),
                    sessions: sessions.clone(),
                },
            )
            .context("restart aborted; the host and its sessions are unchanged")?;
            let mut dispatched = false;
            let outcome = administration::stop_host_prepared(host, SHUTDOWN_TIMEOUT, |observed| {
                ensure!(
                    observed == daemon_id,
                    "host daemon changed during restart preparation"
                );
                dispatched = true;
                Ok(())
            });
            let deadline = std::time::Instant::now() + SHUTDOWN_TIMEOUT;
            match outcome {
                Ok(_) => {}
                Err(error) if !dispatched => {
                    // Nothing stopped: a fresh capture is void, a retained one still pending.
                    if !resumed {
                        remove_intent(host)?;
                    }
                    return Err(
                        error.context("restart aborted; the host and its sessions are unchanged")
                    );
                }
                // A refusal after admission can follow a started drain (cleanup
                // failure, concurrent stop); only the host lease proves the outcome.
                Err(error) => warnings.push(format!("{error:#}")),
            }
            wait_for_release(host, deadline).context(
                "restart intent retained; rerun bkpr daemon restart once the old host has exited",
            )?;
            (daemon_id, sessions, resumed)
        }
    };
    let owner = start_host(host, launch, &server, &runtime, &cancellation, true).with_context(|| {
        format!(
            "the old host stopped but {} did not start; restart intent retained, rerun bkpr daemon restart",
            server.display()
        )
    })?;
    drop(lock);
    let mut reopened = Vec::with_capacity(sessions.len());
    let mut failures = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        match reopen(&roots, &owner, session, options, &cancellation) {
            Ok((report, complete)) => {
                if !complete {
                    failures.push(serde_json::json!({
                        "name": session.name,
                        "error": "not every owned pane is running; their saved recovery state is kept (see bkprd.log)",
                    }));
                }
                reopened.push(report);
            }
            Err(error) => failures.push(serde_json::json!({
                "name": session.name,
                "error": format!("{error:#}"),
            })),
        }
        // Keep only sessions not yet attempted, so an interrupted pass never
        // revives one the user has since closed.
        if let Err(error) = write_intent(
            host,
            &Intent {
                version: INTENT_VERSION,
                previous_daemon_id: previous.clone(),
                sessions: sessions[index + 1..].to_vec(),
            },
        ) {
            warnings.push(format!("recording restart progress: {error:#}"));
        }
    }
    remove_intent(host)?;
    let success = failures.is_empty();
    Ok(RestartReceipt {
        report: serde_json::json!({
            "restarted": true,
            "resumed": resumed,
            "previous": {"daemon_id": previous},
            "daemon": {
                "daemon_id": owner.daemon_id,
                "pid": owner.pid,
                "executable": bkpr_protocol::path_wire::WirePath(&server),
            },
            "sessions": reopened,
            "failures": failures,
            "warnings": warnings,
        }),
        success,
    })
}

/// Reopen one captured session with cold-open restoration and report its panes.
fn reopen(
    roots: &Roots,
    owner: &DaemonInfo,
    session: &PendingSession,
    options: &RestartOptions<'_>,
    cancellation: &CancellationToken,
) -> Result<(serde_json::Value, bool)> {
    let paths = roots.named(&session.name)?;
    let stored = read_manifest(&paths.state_root)?.context("session manifest disappeared")?;
    ensure!(
        stored.session_id == session.session_id,
        "stored session identity changed during restart"
    );
    let mut defaults = options.defaults.clone();
    if let Some(directories) = &session.directories {
        if !options.override_cwd {
            defaults.cwd.clone_from(&directories.cwd);
        }
        if !options.override_home {
            defaults.home.clone_from(&directories.home);
            defaults.isolated_environment = directories.isolated_environment;
        }
    }
    // An idle headless session stays empty; otherwise restore with the current shell.
    let initial = session
        .panes
        .as_ref()
        .is_none_or(|panes| !panes.is_empty())
        .then(|| initial_spec(&defaults, restore_size()));
    let info = open_on_host(&paths, owner, defaults, initial, cancellation)?;
    ensure!(
        info.session_id == session.session_id,
        "reopened session changed its persistent identity"
    );
    let registry = inspect_registry(&paths.socket)?;
    let owned: Vec<_> = owned_panes(&registry).collect();
    let missing: Vec<&String> = session
        .panes
        .iter()
        .flatten()
        .filter(|id| !owned.iter().any(|pane| &pane.id == *id))
        .collect();
    let complete =
        missing.is_empty() && owned.iter().all(|pane| pane.status == PaneStatus::Running);
    let panes: Vec<_> = owned
        .iter()
        .map(|pane| {
            serde_json::json!({
                "pane_id": pane.id,
                "status": pane.status,
                "cwd": bkpr_protocol::path_wire::WirePath(&pane.cwd),
            })
        })
        .collect();
    Ok((
        serde_json::json!({
            "name": info.name,
            "session_id": info.session_id,
            "session_instance_id": info.session_instance_id,
            "panes": panes,
            "missing_panes": missing,
        }),
        complete,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(name: &str, panes: Option<Vec<String>>) -> PendingSession {
        PendingSession {
            name: name.into(),
            session_id: format!("{name}-id"),
            panes,
            directories: None,
        }
    }

    #[test]
    fn retried_intent_merges_each_session_once_preferring_the_live_capture() {
        let live = Some(vec!["fresh".to_owned()]);
        let merged = merge(
            vec![pending("b", None), pending("a", live.clone())],
            vec![pending("c", None), pending("a", None)],
        );
        let names: Vec<_> = merged.iter().map(|session| session.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(merged[0].panes, live);
    }
}
