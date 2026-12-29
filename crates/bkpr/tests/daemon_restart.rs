//! `bkpr daemon restart` against real private hosts started from distinct executables.
use anyhow::{Context, Result, ensure};
use bkpr_client::transport;
use bkpr_protocol::{
    Axis, DaemonInfo, Operation, PaneSpawnEntry, PaneSpawnSpec, PaneStatus, RegistrySnapshot,
    Request, SessionEndpoint, SessionInfo, Size, SpawnDefaults, SpawnLayoutNode,
    wire::{self, Codec},
};
use std::{
    fs,
    io::{BufRead, Read},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

/// Shell used by both generations; restored panes record their directory.
const RESTORED_SHELL: &str = "printf '%s\\n' \"$PWD\" >> \"$HOME/restored\"; exec sleep 600";

struct Host {
    _directory: tempfile::TempDir,
    root: PathBuf,
    /// Explicit private namespace, or the XDG default namespace when absent.
    namespace: Option<(PathBuf, PathBuf)>,
    old: Option<Child>,
}

impl Host {
    fn new(explicit: bool) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("br").tempdir_in("/tmp")?;
        let root = directory.path().canonicalize()?;
        for name in [
            "home", "run", "state", "config", "cache", "data", "bin", "old", "work",
        ] {
            fs::DirBuilder::new().mode(0o700).create(root.join(name))?;
        }
        let cli = Path::new(env!("CARGO_BIN_EXE_bkpr"));
        let server = std::env::var_os("BKPR_TEST_SERVER")
            .map_or_else(|| cli.with_file_name("bkprd"), PathBuf::from);
        link(cli, &root.join("bin/bkpr"))?;
        // The running generation and its replacement live at distinct paths.
        link(&server, &root.join("bin/bkprd"))?;
        link(&server, &root.join("old/bkprd"))?;
        let namespace = explicit.then(|| (root.join("ns/d"), root.join("ns/state")));
        if explicit {
            fs::DirBuilder::new().mode(0o700).create(root.join("ns"))?;
        }
        Ok(Self {
            _directory: directory,
            root,
            namespace,
            old: None,
        })
    }

    fn socket(&self) -> PathBuf {
        self.namespace.as_ref().map_or_else(
            || self.root.join("run/bkpr/d"),
            |(socket, _)| socket.clone(),
        )
    }

    fn state_root(&self) -> PathBuf {
        self.namespace
            .as_ref()
            .map_or_else(|| self.root.join("state/bkpr"), |(_, state)| state.clone())
    }

    fn session_socket(&self, name: &str) -> Result<PathBuf> {
        Ok(self
            .socket()
            .parent()
            .context("host socket parent")?
            .join(bkpr_protocol::session_key(name)?)
            .join("s"))
    }

    fn environment(&self, command: &mut Command) {
        command.env_clear().current_dir(&self.root);
        for (variable, directory) in [
            ("HOME", "home"),
            ("XDG_RUNTIME_DIR", "run"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
        ] {
            command.env(variable, self.root.join(directory));
        }
        command
            .env("SHELL", "/bin/sh")
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("TERM", "xterm-256color");
    }

    /// Start the "old" generation directly from its own executable path.
    fn start_old(&mut self) -> Result<DaemonInfo> {
        self.start_daemon(&self.root.join("old/bkprd"), false)
    }

    fn start_daemon(&mut self, executable: &Path, restart: bool) -> Result<DaemonInfo> {
        let mut command = Command::new(executable);
        self.environment(&mut command);
        command
            .arg("--socket")
            .arg(self.socket())
            .arg("--state-root")
            .arg(self.state_root())
            .arg("--bkpr")
            .arg(self.root.join("bin/bkpr"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if restart {
            command.arg("--restart");
        }
        let mut child = command.spawn()?;
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().context("daemon stdout")?)
            .read_line(&mut ready)?;
        ensure!(
            ready.contains("\"ready\":true"),
            "daemon not ready: {ready}"
        );
        self.old = Some(child);
        self.daemon()
    }

    fn daemon(&self) -> Result<DaemonInfo> {
        Ok(serde_json::from_value(
            transport::checked(&self.socket(), Operation::DaemonInfo)?["daemon"].take(),
        )?)
    }

    fn spec(&self, cwd: &Path, script: &str) -> PaneSpawnSpec {
        PaneSpawnSpec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: cwd.to_owned(),
            home: self.root.join("home"),
            isolated_environment: true,
            size: Size {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            title: None,
        }
    }

    /// Open a session whose first pane records its PID before sleeping.
    fn open(&self, name: &str, cwd: &Path) -> Result<SessionInfo> {
        self.open_with(name, cwd, true)
    }

    /// Open a session with `cwd` defaults; `run` starts its first pane, else it stays headless.
    fn open_with(&self, name: &str, cwd: &Path, run: bool) -> Result<SessionInfo> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(cwd)?;
        let spec = self.spec(cwd, "echo $$ >> \"$HOME/old-pids\"; exec sleep 600");
        let endpoint: SessionEndpoint = serde_json::from_value(transport::checked(
            &self.socket(),
            Operation::SessionOpen {
                name: name.into(),
                defaults: Some(Box::new(SpawnDefaults {
                    argv: spec.argv.clone(),
                    cwd: cwd.to_owned(),
                    home: spec.home.clone(),
                    isolated_environment: true,
                    shell: None,
                })),
                initial: run.then_some(spec),
            },
        )?)?;
        Ok(endpoint.session)
    }

    fn registry(&self, name: &str) -> Result<RegistrySnapshot> {
        Ok(serde_json::from_value(
            transport::checked(&self.session_socket(name)?, Operation::Inspect)?["registry"].take(),
        )?)
    }

    /// Split the session's first window with a second pane in `cwd`.
    fn split(&self, name: &str, cwd: &Path) -> Result<()> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(cwd)?;
        let registry = self.registry(name)?;
        let workspace = &registry.workspaces[0];
        let window = &workspace.windows[0];
        let Some(bkpr_protocol::LayoutNode::Leaf { pane_id }) = &window.layout else {
            anyhow::bail!("expected one leaf");
        };
        transport::checked(
            &self.session_socket(name)?,
            Operation::PaneSpawn {
                workspace_id: Some(workspace.id.clone()),
                window_id: Some(window.id.clone()),
                expected_revision: Some(window.revision),
                panes: vec![PaneSpawnEntry {
                    reference: "pane".into(),
                    spec: self.spec(cwd, "echo $$ >> \"$HOME/old-pids\"; exec sleep 600"),
                }],
                layout: Some(SpawnLayoutNode::Split {
                    axis: Axis::Vertical,
                    ratio: 400,
                    first: Box::new(SpawnLayoutNode::Existing {
                        pane_id: pane_id.clone(),
                    }),
                    second: Box::new(SpawnLayoutNode::New {
                        reference: "pane".into(),
                    }),
                }),
            },
        )?;
        Ok(())
    }

    fn bkpr(&self, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(self.root.join("bin/bkpr"));
        self.environment(&mut command);
        let split = args.len().min(2);
        command.args(&args[..split]);
        if let Some((socket, state)) = &self.namespace
            && args.first() == Some(&"daemon")
        {
            command.arg("--socket").arg(socket);
            command.arg("--state-root").arg(state);
        }
        command.args(&args[split..]);
        Ok(command.output()?)
    }

    fn restart(&self, extra: &[&str]) -> Result<Output> {
        let mut args = vec!["daemon", "restart"];
        args.extend_from_slice(extra);
        args.extend(["--", "/bin/sh", "-c", RESTORED_SHELL]);
        self.bkpr(&args)
    }

    fn intent(&self) -> PathBuf {
        self.state_root().join(bkpr_protocol::RESTART_INTENT_FILE)
    }

    /// Reap the old generation, which must have exited cleanly by itself.
    fn reap_old(&mut self) -> Result<()> {
        let mut child = self.old.take().context("old generation")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "old host exited with {status}");
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "old host did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn old_pids(&self) -> Result<Vec<i32>> {
        Ok(fs::read_to_string(self.root.join("home/old-pids"))?
            .lines()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.socket().exists() {
            let _ = self.bkpr(&["daemon", "stop"]);
        }
        if let Some(mut child) = self.old.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn link(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to)?;
        fs::set_permissions(to, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn receipt(output: &Output) -> Result<serde_json::Value> {
    ensure!(
        output.status.success(),
        "restart failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Register an attachment and return its lifetime stream and authority.
fn register(
    socket: &Path,
    session: &SessionInfo,
) -> Result<(UnixStream, bkpr_protocol::ClientAuthority)> {
    let mut lifetime = UnixStream::connect(socket)?;
    lifetime.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut codec = Codec::new();
    let bytes = codec.encode_request(&Request::new(register_operation(session)))?;
    wire::write_frame(&mut lifetime, wire::Kind::Request, bytes)?;
    let response = wire::decode_response_owned(wire::read_frame(
        &mut lifetime,
        wire::Kind::Response,
        wire::MAX_RESPONSE,
    )?)?;
    ensure!(response.ok, "registration rejected: {:?}", response.error);
    let mut value = response
        .result
        .context("registration result")?
        .into_json()?;
    Ok((lifetime, serde_json::from_value(value["client"].take())?))
}

fn register_operation(session: &SessionInfo) -> Operation {
    Operation::ClientRegister {
        session_id: session.session_id.clone(),
        daemon_id: session.daemon_id.clone(),
        session_instance_id: session.session_instance_id.clone(),
    }
}

fn alive(pid: i32) -> bool {
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

/// Layout identity: workspaces, windows and split trees, ignoring revisions.
fn layout(registry: &RegistrySnapshot) -> serde_json::Value {
    serde_json::Value::Array(
        registry
            .workspaces
            .iter()
            .map(|workspace| {
                serde_json::json!({
                    "id": workspace.id,
                    "name": workspace.name,
                    "windows": workspace.windows.iter().map(|window| serde_json::json!({
                        "id": window.id,
                        "layout": window.layout,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

fn wait_for_lines(path: &Path, count: usize) -> Result<Vec<String>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let lines: Vec<String> = fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        if lines.len() >= count {
            return Ok(lines);
        }
        ensure!(
            Instant::now() < deadline,
            "only {} of {count} lines",
            lines.len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn restart_replaces_the_executable_and_restores_only_running_sessions() -> Result<()> {
    let mut host = Host::new(false)?;
    let old = host.start_old()?;
    let work = host.root.join("work");
    let alpha = host.open("alpha", &work.join("alpha"))?;
    host.split("alpha", &work.join("alpha-split"))?;
    let beta = host.open("beta / λ", &work.join("beta"))?;
    host.open("stopped", &work.join("stopped"))?;
    wait_for_lines(&host.root.join("home/old-pids"), 4)?;
    // A stopped session keeps its stored record but must not be revived.
    transport::checked(&host.session_socket("stopped")?, Operation::Shutdown)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.session_socket("stopped")?.exists() {
        ensure!(Instant::now() < deadline, "stopped session socket survived");
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = [host.registry("alpha")?, host.registry("beta / λ")?];
    let old_pids = host.old_pids()?;

    let report = receipt(&host.restart(&[])?)?;
    host.reap_old()?;

    assert_eq!(report["previous"]["daemon_id"], old.daemon_id);
    assert_eq!(report["resumed"], false);
    assert_eq!(report["failures"], serde_json::json!([]));
    let current = host.daemon()?;
    assert_ne!(current.daemon_id, old.daemon_id);
    assert_ne!(current.pid, old.pid);
    assert_eq!(report["daemon"]["daemon_id"], current.daemon_id);
    assert_eq!(report["daemon"]["pid"], current.pid);
    let replacement = host.root.join("bin/bkprd");
    assert_eq!(
        report["daemon"]["executable"],
        replacement.to_str().unwrap()
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        fs::read_link(format!("/proc/{}/exe", current.pid))?,
        replacement
    );

    let names: Vec<_> = report["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["alpha", "beta / λ"]);
    assert!(!host.session_socket("stopped")?.exists());
    for (session, previous) in [(&alpha, &before[0]), (&beta, &before[1])] {
        let info: SessionInfo = serde_json::from_value(
            transport::checked(&host.session_socket(&session.name)?, Operation::SessionInfo)?
                ["session"]
                .take(),
        )?;
        assert_eq!(info.session_id, session.session_id);
        assert_eq!(info.daemon_id, current.daemon_id);
        assert_ne!(info.session_instance_id, session.session_instance_id);
        let restored = host.registry(&session.name)?;
        assert_eq!(layout(&restored), layout(previous));
        for pane in &previous.panes {
            let now = restored
                .panes
                .iter()
                .find(|candidate| candidate.id == pane.id)
                .context("restored pane identity")?;
            assert_eq!(now.status, PaneStatus::Running);
            assert_eq!(now.cwd, pane.cwd);
        }
    }
    let mut restored = wait_for_lines(&host.root.join("home/restored"), 3)?;
    restored.sort();
    let mut expected: Vec<_> = ["alpha", "alpha-split", "beta"]
        .iter()
        .map(|name| work.join(name).to_str().unwrap().to_owned())
        .collect();
    expected.sort();
    assert_eq!(restored, expected);
    for pid in old_pids {
        assert!(!alive(pid), "old pane process {pid} survived the restart");
    }
    assert!(!host.intent().exists());
    Ok(())
}

#[test]
fn failed_replacement_start_retains_intent_and_a_retry_resumes_it() -> Result<()> {
    let mut host = Host::new(true)?;
    let old = host.start_old()?;
    let session = host.open("bkpr", &host.root.join("work/main"))?;
    wait_for_lines(&host.root.join("home/old-pids"), 1)?;
    let broken = host.root.join("bin/broken");
    fs::write(&broken, "#!/bin/sh\nexit 3\n")?;
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o700))?;

    let socket = host.session_socket("bkpr")?;
    let (mut lifetime, authority) = register(&socket, &session)?;

    let failed = host.restart(&["--bkprd", broken.to_str().unwrap()])?;
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("restart intent retained"), "{stderr}");
    host.reap_old()?;
    assert!(host.intent().exists());
    assert!(host.daemon().is_err());
    for pid in host.old_pids()? {
        assert!(!alive(pid), "old pane process {pid} survived the restart");
    }

    let report = receipt(&host.restart(&[])?)?;
    assert_eq!(report["resumed"], true);
    assert_eq!(report["previous"]["daemon_id"], old.daemon_id);
    assert_eq!(report["sessions"][0]["session_id"], session.session_id);
    assert_eq!(report["failures"], serde_json::json!([]));
    assert!(!host.intent().exists());
    wait_for_lines(&host.root.join("home/restored"), 1)?;

    // The old attachment ended with its host; its authority and runtime
    // identity are not accepted by the reopened session instance.
    let mut rest = Vec::new();
    match lifetime.read_to_end(&mut rest) {
        Ok(_) => {}
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
    }
    let stale = Operation::Client {
        authority,
        request: Box::new(Operation::ClientActivate {
            detach_others: false,
            agent_socket: None,
            widgets: false,
        }),
    };
    for operation in [stale, register_operation(&session)] {
        let response = transport::request(&socket, &Request::new(operation))?;
        assert!(!response.ok, "stale client authority was accepted");
    }
    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    let reopened = SessionInfo {
        name: text(&report["sessions"][0]["name"]),
        session_id: text(&report["sessions"][0]["session_id"]),
        daemon_id: text(&report["daemon"]["daemon_id"]),
        session_instance_id: text(&report["sessions"][0]["session_instance_id"]),
    };
    register(&socket, &reopened)?;
    Ok(())
}

#[test]
fn an_ordinary_start_discards_an_interrupted_restart() -> Result<()> {
    let mut host = Host::new(false)?;
    host.start_old()?;
    host.open("bkpr", &host.root.join("work/main"))?;
    let broken = host.root.join("bin/broken");
    fs::write(&broken, "#!/bin/sh\nexit 3\n")?;
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o700))?;
    assert!(
        !host
            .restart(&["--bkprd", broken.to_str().unwrap()])?
            .status
            .success()
    );
    host.reap_old()?;
    assert!(host.intent().exists());

    // A later cold start that is not this restart supersedes the retained set.
    let ordinary = host.root.join("bin/bkprd");
    host.start_daemon(&ordinary, false)?;
    assert!(!host.intent().exists());
    let report = receipt(&host.restart(&[])?)?;
    assert_eq!(report["resumed"], false);
    assert_eq!(report["sessions"], serde_json::json!([]));
    host.reap_old()?;
    assert!(!host.session_socket("bkpr")?.exists());
    Ok(())
}

#[test]
fn restart_without_a_host_or_with_a_partial_namespace_changes_nothing() -> Result<()> {
    let host = Host::new(false)?;
    let output = host.restart(&[])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no host daemon is running"));
    for directory in ["run", "state"] {
        assert!(
            host.root.join(directory).read_dir()?.next().is_none(),
            "restart created {directory} state without a host"
        );
    }
    let socket = host.root.join("run/d");
    let partial = host.bkpr(&["daemon", "restart", "--socket", socket.to_str().unwrap()])?;
    assert!(!partial.status.success());
    assert!(String::from_utf8_lossy(&partial.stderr).contains("--state-root"));
    Ok(())
}

#[test]
fn restart_keeps_session_defaults_and_headless_sessions_and_reports_partial_restores() -> Result<()>
{
    let mut host = Host::new(false)?;
    host.start_old()?;
    let work = host.root.join("work");
    host.open("kept", &work.join("kept"))?;
    host.open_with("headless", &work.join("headless"), false)?;
    host.open("lost", &work.join("lost"))?;
    wait_for_lines(&host.root.join("home/old-pids"), 2)?;
    // A saved directory that no longer exists is reported, never substituted.
    fs::remove_dir(work.join("lost"))?;

    let output = host.restart(&[])?;
    host.reap_old()?;
    assert!(!output.status.success(), "a partial restore must fail");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let failed: Vec<_> = report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| failure["name"].as_str().unwrap())
        .collect();
    assert_eq!(failed, ["lost"]);
    assert_eq!(report["sessions"].as_array().unwrap().len(), 3);
    assert!(!host.intent().exists());

    let lost = host.registry("lost")?;
    assert_eq!(lost.panes.len(), 1);
    assert_ne!(lost.panes[0].status, PaneStatus::Running);
    assert_eq!(lost.panes[0].cwd, work.join("lost"));
    assert!(host.registry("headless")?.panes.is_empty());
    let defaults: SpawnDefaults = serde_json::from_value(
        transport::checked(&host.session_socket("kept")?, Operation::SessionInfo)?
            ["spawn_defaults"]
            .take(),
    )?;
    assert_eq!(defaults.cwd, work.join("kept"));
    assert_eq!(defaults.home, host.root.join("home"));
    assert!(defaults.isolated_environment);
    assert_eq!(defaults.argv, ["/bin/sh", "-c", RESTORED_SHELL]);
    wait_for_lines(&host.root.join("home/restored"), 1)?;
    Ok(())
}
