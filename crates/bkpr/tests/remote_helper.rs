use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    DaemonInfo, Operation, PROTOCOL_VERSION, PaneStatus, RegistrySnapshot, SessionInfo,
    remote_wire::{self, Codec, Control, Hello},
    wire::{self, Kind},
};
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private_command(binary: &Path, root: &Path) -> Command {
    let mut command = Command::new(binary);
    command.env_clear().current_dir(root);
    for (variable, directory) in [
        ("HOME", "home"),
        ("XDG_RUNTIME_DIR", "run"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
    ] {
        command.env(variable, root.join(directory));
    }
    command
}

fn private_directories(root: &Path) -> Result<()> {
    for directory in ["home", "run", "state", "config", "cache", "data"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(directory))?;
    }
    Ok(())
}

fn spawn_helper(mut command: Command, open_session: bool) -> Result<(Helper, UnixStream)> {
    let (client, child) = UnixStream::pair()?;
    client.set_read_timeout(Some(Duration::from_secs(20)))?;
    client.set_write_timeout(Some(Duration::from_secs(20)))?;
    command.args(["__remote-helper", "--stdio"]);
    if open_session {
        command.args(["--open-session", "97", "31", "9", "18"]);
    }
    let helper = Helper(
        command
            .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(child)))
            .stderr(Stdio::piped())
            .spawn()?,
    );
    Ok((helper, client))
}

fn send_hello(
    stream: &mut UnixStream,
    session_name: &str,
    incompatible: bool,
    forward_agent: bool,
) -> Result<()> {
    let mut codec = Codec::new();
    let mut payload = codec
        .encode(&Control::Hello(Hello {
            session_name: session_name.into(),
            native_family: PROTOCOL_VERSION,
            required_capabilities: 0,
            connection_nonce: [0xab; 32],
            forward_agent,
        }))?
        .to_vec();
    if incompatible {
        // The public codec rejects unsupported families when encoding, so mutate
        // only that field of an otherwise valid Hello to exercise the receiver.
        let family = PROTOCOL_VERSION.to_le_bytes();
        let mut offsets = payload
            .windows(family.len())
            .enumerate()
            .filter_map(|(i, bytes)| (bytes == family).then_some(i));
        let offset = offsets.next().expect("encoded native family");
        assert_eq!(offsets.next(), None, "native family fixture is ambiguous");
        payload[offset..offset + family.len()]
            .copy_from_slice(&(PROTOCOL_VERSION + 1).to_le_bytes());
        let error = remote_wire::decode(&payload).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported remote native wire family")
        );
    }
    send_control(stream, &payload, true)
}

fn send_control(stream: &mut UnixStream, payload: &[u8], open: bool) -> Result<()> {
    let frame = remote_wire::encode_frame(payload)?;
    // Yamux Data on the first client stream; the initial frame has SYN.
    let mut header = [0, 0, 0, u8::from(open), 0, 0, 0, 1, 0, 0, 0, 0];
    header[8..].copy_from_slice(&u32::try_from(frame.len())?.to_be_bytes());
    stream.write_all(&header)?;
    stream.write_all(&frame)?;
    Ok(())
}

fn receive_control(stream: &mut UnixStream) -> Result<Control> {
    let mut data = Vec::new();
    loop {
        let mut header = [0; 12];
        stream.read_exact(&mut header)?;
        ensure!(header[0] == 0, "unexpected yamux version");
        match header[1] {
            1 | 2 => continue, // Window update or ping; no Data payload.
            0 => {}
            kind => anyhow::bail!("unexpected yamux frame kind {kind}"),
        }
        ensure!(header[4..8] == 1_u32.to_be_bytes(), "unexpected stream");
        let length = u32::from_be_bytes(header[8..].try_into()?) as usize;
        let start = data.len();
        ensure!(
            length <= remote_wire::MAX_CONTROL + remote_wire::HEADER_LEN - start,
            "unexpected yamux control payload length"
        );
        data.resize(start + length, 0);
        stream.read_exact(&mut data[start..])?;
        if let Some(header) = data.first_chunk::<{ remote_wire::HEADER_LEN }>() {
            let expected = remote_wire::frame_payload_len(header)?;
            if data.len() >= remote_wire::HEADER_LEN + expected {
                return remote_wire::decode(&data[remote_wire::HEADER_LEN..][..expected]);
            }
        }
    }
}

fn assert_rejected_before_bootstrap(
    open_session: bool,
    incompatible: bool,
    forward_agent: bool,
    diagnostic: &str,
) -> Result<()> {
    let temp = tempfile::tempdir_in("/tmp")?;
    let root = temp.path().canonicalize()?;
    private_directories(&root)?;
    let binary = Path::new(env!("CARGO_BIN_EXE_bkpr"));
    let (mut helper, mut client) = spawn_helper(private_command(binary, &root), open_session)?;
    send_hello(&mut client, "wire admission", incompatible, forward_agent)?;
    std::io::copy(&mut client, &mut std::io::sink())?;
    let mut stderr = String::new();
    helper
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)?;
    assert!(!helper.0.wait()?.success());
    assert!(
        stderr.contains(diagnostic),
        "unexpected helper diagnostic: {stderr}"
    );
    for directory in ["home", "run", "state"] {
        assert!(
            root.join(directory).read_dir()?.next().is_none(),
            "helper modified private {directory} on rejection"
        );
    }
    Ok(())
}

#[test]
fn incompatible_hello_is_rejected_at_the_wire_boundary() -> Result<()> {
    // Both admission cases request forwarding without SSH_AUTH_SOCK. This
    // request must fail before even consulting the forwarding environment.
    assert_rejected_before_bootstrap(true, true, true, "unsupported remote native wire family")
}

#[test]
fn requested_forwarding_without_a_socket_does_not_bootstrap() -> Result<()> {
    assert_rejected_before_bootstrap(true, false, true, "provided no SSH_AUTH_SOCK")
}

#[test]
fn existing_only_helper_does_not_open_an_absent_session() -> Result<()> {
    assert_rejected_before_bootstrap(false, false, false, "session runtime directory is absent")
}

#[test]
fn incompatible_daemon_identity_is_a_framed_session_refusal() -> Result<()> {
    let host = ColdHost::new()?;
    let name = "incompatible live session";
    let key = bkpr_protocol::session_key(name)?;
    for path in [
        host.root.join("state/bkpr/sessions"),
        host.root.join("run/bkpr").join(&key),
    ] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    let socket = host.root.join("run/bkpr").join(&key).join("s");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let daemon_family = PROTOCOL_VERSION - 1;
    for open_session in [false, true] {
        let (mut helper, mut client) = spawn_helper(host.command(), open_session)?;
        send_hello(&mut client, name, false, false)?;
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 3000) }, 1);
        let (mut native, _) = listener.accept()?;
        native.set_read_timeout(Some(Duration::from_secs(3)))?;
        let payload = wire::read_frame(&mut native, Kind::Request, wire::MAX_REQUEST)?;
        assert!(matches!(
            wire::decode_request(&payload)?.operation,
            Operation::SessionInfo
        ));
        let mut incompatible = wire::encode_frame(Kind::Response, b"")?;
        incompatible[4..8].copy_from_slice(&daemon_family.to_le_bytes());
        native.write_all(&incompatible)?;
        let Control::Failure(failure) = receive_control(&mut client)? else {
            anyhow::bail!("expected a session refusal before Welcome");
        };
        assert!(failure.message.contains(&format!(
            "unsupported Bkpr wire family {daemon_family}; expected {PROTOCOL_VERSION}"
        )));
        assert!(!failure.message.contains("request outcome unknown"));
        assert!(failure.incompatible_native_family.is_none());
        drop(client);
        assert!(!helper.0.wait()?.success());
        assert!(!host.socket().exists());
    }
    Ok(())
}

struct ColdHost {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl ColdHost {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let root = directory.path().canonicalize()?;
        private_directories(&root)?;
        link_executable(Path::new(env!("CARGO_BIN_EXE_bkpr")), &root.join("bkpr"))?;
        Ok(Self {
            _directory: directory,
            root,
        })
    }

    fn socket(&self) -> PathBuf {
        self.root.join("run/bkpr/d")
    }

    fn command(&self) -> Command {
        let mut command = private_command(&self.root.join("bkpr"), &self.root);
        command
            .env("SHELL", "/bin/sh")
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .env("SSH_AUTH_SOCK", self.root.join("not-forwarded"));
        command
    }
}

impl Drop for ColdHost {
    fn drop(&mut self) {
        if self.socket().exists() {
            let _ = self.command().args(["daemon", "stop"]).output();
        }
    }
}

fn link_executable(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).with_context(|| {
            format!("installing private test executable from {}", from.display())
        })?;
    }
    Ok(())
}

fn resolve_cold_fixture(host: &ColdHost, open_session: bool) -> Result<SessionInfo> {
    let (mut helper, mut client) = spawn_helper(host.command(), open_session)?;
    send_hello(&mut client, "cold / λ", false, false)?;
    let control = receive_control(&mut client)?;
    let Control::Welcome(welcome) = control else {
        anyhow::bail!("expected a Welcome from the actual resolver, got {control:?}");
    };
    assert_eq!(welcome.connection_nonce, [0xab; 32]);
    assert_eq!(welcome.agent_socket, None);
    let mut codec = Codec::new();
    send_control(&mut client, codec.encode(&Control::Close)?, false)?;
    std::io::copy(&mut client, &mut std::io::sink())?;
    assert!(helper.0.wait()?.success());
    Ok(welcome.session)
}

#[test]
fn cold_remote_resolver_opens_once_and_existing_only_reattaches() -> Result<()> {
    use bkpr_client::transport;
    let host = ColdHost::new()?;
    let test_cli = Path::new(env!("CARGO_BIN_EXE_bkpr"));
    let server = std::env::var_os("BKPR_TEST_SERVER")
        .map_or_else(|| test_cli.with_file_name("bkprd"), PathBuf::from);
    link_executable(&server, &host.root.join("bkprd"))?;
    assert!(!host.socket().exists());
    let first = resolve_cold_fixture(&host, true)?;
    assert_eq!(first.name, "cold / λ");

    let owner = || -> Result<DaemonInfo> {
        Ok(serde_json::from_value(
            transport::checked(&host.socket(), Operation::DaemonInfo)?["daemon"].take(),
        )?)
    };
    let original_owner = owner()?;
    assert_eq!(first.daemon_id, original_owner.daemon_id);
    let socket = host
        .root
        .join("run/bkpr")
        .join(bkpr_protocol::session_key(&first.name)?)
        .join("s");
    let registry = || -> Result<RegistrySnapshot> {
        Ok(serde_json::from_value(
            transport::checked(&socket, Operation::Inspect)?["registry"].take(),
        )?)
    };
    let before = registry()?;
    assert_eq!(before.workspaces.len(), 1);
    assert_eq!(before.panes.len(), 1);
    assert_eq!(before.panes[0].status, PaneStatus::Running);
    assert_eq!(before.panes[0].cwd, host.root);
    assert_eq!(before.panes[0].home, host.root.join("home"));
    let pane = transport::checked(
        &socket,
        Operation::Pane {
            pane_id: before.panes[0].id.clone(),
            request: bkpr_protocol::PaneRequest::Inspect,
        },
    )?;
    assert_eq!(
        pane["frame"]["size"],
        serde_json::json!({"cols": 97, "rows": 31, "cell_width": 9, "cell_height": 18})
    );
    assert_eq!(resolve_cold_fixture(&host, false)?, first);
    let after = registry()?;
    assert_eq!(after.workspaces.len(), 1);
    assert_eq!(after.panes.len(), 1);
    assert_eq!(after.workspaces[0].id, before.workspaces[0].id);
    assert_eq!(after.panes[0].id, before.panes[0].id);
    assert_eq!(owner()?.pid, original_owner.pid);
    let stopped = host.command().args(["daemon", "stop"]).output()?;
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    Ok(())
}

#[test]
fn missing_remote_sibling_identifies_the_ssh_host_and_remote_option() -> Result<()> {
    let host = ColdHost::new()?;
    let (mut helper, mut client) = spawn_helper(host.command(), true)?;
    send_hello(&mut client, "missing sibling", false, false)?;
    let Control::Failure(failure) = receive_control(&mut client)? else {
        anyhow::bail!("expected a remote sibling diagnostic");
    };
    assert!(failure.message.contains("on the SSH host"));
    assert!(failure.message.contains("--remote-bkpr-bin PATH"));
    assert!(!failure.message.contains("--bkprd PATH"));
    assert!(!host.socket().exists());
    std::io::copy(&mut client, &mut std::io::sink())?;
    assert!(!helper.0.wait()?.success());
    Ok(())
}
