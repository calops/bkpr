//! Direct remote attachment boundary. Session discovery stays on the remote host.
use anyhow::{Context, Result, ensure};
use bkpr_client::{
    remote::{RemoteSession, RemoteTarget, ResolvedSession},
    transport::Lifecycle,
};
use bkpr_protocol::{Operation, SessionInfo, Size, remote_wire::Hello};
use clap::ArgMatches;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

// JSON exists only at this CLI boundary; the SSH transport carries bounded binary frames.
const MAX_OPERATION_BYTES: usize = 8 * 1024 * 1024;
const INPUT_CHUNK_BYTES: usize = 16 * 1024;

/// Run the SSH helper, permitting bootstrap only when given initial TUI geometry.
pub fn serve_helper(open_size: Option<Size>) -> Result<()> {
    bkpr_client::remote::serve_helper(move |hello, cancellation| {
        resolve_helper(hello, open_size, cancellation, || {
            std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from)
        })
    })
}

fn resolve_helper(
    hello: &Hello,
    open_size: Option<Size>,
    cancellation: &CancellationToken,
    inherited_agent_socket: impl FnOnce() -> Option<PathBuf>,
) -> Result<ResolvedSession> {
    hello.validate()?;
    let agent_socket = if hello.forward_agent {
        let socket = inherited_agent_socket()
            .context("agent forwarding requested, but the SSH server provided no SSH_AUTH_SOCK")?;
        validate_agent_socket(&socket)?;
        Some(socket)
    } else {
        None
    };
    let paths = crate::session::Roots::inherited()?.named(&hello.session_name)?;
    resolve_paths(paths, open_size, cancellation, agent_socket)
}

fn resolve_paths(
    paths: crate::session::LocalPaths,
    open_size: Option<Size>,
    cancellation: &CancellationToken,
    agent_socket: Option<PathBuf>,
) -> Result<ResolvedSession> {
    use crate::session::{SessionLaunch, ensure_server, inspect_cancellable};
    let info = match open_size {
        Some(size) => ensure_server(&paths, SessionLaunch::RemoteHelper, size, cancellation)?,
        None => inspect_cancellable(&paths, Some(cancellation))?,
    };
    Ok(ResolvedSession {
        socket: paths.socket,
        info,
        agent_socket,
    })
}

fn validate_agent_socket(socket: &std::path::Path) -> Result<()> {
    ensure!(
        socket.is_absolute()
            && socket.as_os_str().len() <= bkpr_protocol::remote_wire::MAX_AGENT_PATH,
        "the remote SSH_AUTH_SOCK must be a bounded absolute path"
    );
    let metadata = std::fs::symlink_metadata(socket)
        .context("checking the remote forwarded SSH agent socket")?;
    ensure!(
        metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
        "the remote SSH_AUTH_SOCK must be an absolute owned Unix socket, not a symlink"
    );
    Ok(())
}

pub fn tui_target(matches: &ArgMatches, host: String, name: String) -> RemoteTarget {
    RemoteTarget {
        destination: host,
        session_name: name,
        helper: matches.get_one::<PathBuf>("remote-bkpr-bin").cloned(),
        ssh_config: matches.get_one::<PathBuf>("ssh-config").cloned(),
        forward_agent: matches.get_flag("forward-agent"),
        detach_others: matches.get_flag("detach-others"),
    }
}

fn target(matches: &ArgMatches) -> Result<RemoteTarget> {
    Ok(tui_target(
        matches,
        matches
            .get_one::<String>("remote")
            .context("remote requires --remote HOST")?
            .clone(),
        matches
            .get_one::<String>("session")
            .cloned()
            .unwrap_or_else(|| crate::session::DEFAULT_SESSION.to_owned()),
    ))
}

/// Catalog calls reuse the single existing remote attachment and its no-replay transport.
pub fn api_call(matches: &ArgMatches, operation: Operation) -> Result<Value> {
    let mut session = RemoteSession::connect(target(matches)?)?;
    let result = session.endpoint().checked(operation);
    let disconnected = session.disconnect();
    match result {
        Ok(value) => {
            if let Err(error) = disconnected {
                eprintln!(
                    "bkpr: native operation completed; remote attachment cleanup failed: {error:#}"
                );
            }
            Ok(value)
        }
        Err(error) => {
            // Dispatch outcome is authoritative even if attachment cleanup also fails.
            let _ = disconnected;
            Err(error)
        }
    }
}

pub fn execute(matches: &ArgMatches) -> Result<()> {
    let remote = matches
        .subcommand_matches("remote")
        .context("missing remote command")?;
    let command = remote
        .subcommand_name()
        .context("missing remote operation")?;
    // Reject invalid one-shot input before establishing even a managed attachment.
    let operation = if command == "request" {
        Some(parse_operation(
            remote
                .subcommand_matches("request")
                .and_then(|args| args.get_one::<String>("payload"))
                .context("request requires an Operation JSON payload")?
                .as_bytes(),
        )?)
    } else {
        None
    };
    let target = target(matches)?;
    if command == "inspect" {
        let session = RemoteSession::inspect(target)?;
        return emit(&mut std::io::stdout().lock(), &json!({"session":session}));
    }
    let mut session = RemoteSession::connect(target)?;
    let endpoint = session.endpoint();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let result = match command {
        "request" => {
            let result = endpoint.checked(operation.context("missing parsed operation")?);
            emit_result(&mut output, result)
        }
        "connect" => {
            let info = session.info().clone();
            let stdin = std::io::stdin();
            run_console(
                &mut stdin.lock(),
                &mut output,
                &info,
                session.lifetime_fd(),
                || session.poll_lifecycle(),
                |operation| endpoint.checked(operation),
            )
        }
        _ => unreachable!("clap restricts remote operations"),
    };
    // Retire only this attachment and owned SSH helper, including on output/input errors.
    // Never issue native Shutdown as part of disconnect.
    let disconnected = session.disconnect();
    result.and(disconnected)
}

fn parse_operation(bytes: &[u8]) -> Result<Operation> {
    ensure!(
        bytes.len() <= MAX_OPERATION_BYTES,
        "Operation JSON exceeds the 8 MiB limit"
    );
    let operation: Operation =
        serde_json::from_slice(bytes).context("decoding a typed Operation")?;
    ensure!(
        !matches!(
            operation,
            Operation::ClientRegister { .. }
                | Operation::Client { .. }
                | Operation::ClientActivate { .. }
                | Operation::ClientDetach
                | Operation::HarnessBegin { .. }
                | Operation::HarnessEvent { .. }
                | Operation::HarnessContext { .. }
                | Operation::Agent { .. }
        ),
        "attachment and harness authority cannot be supplied through the operation console"
    );
    ensure!(
        !matches!(
            operation,
            Operation::Roles {
                request: bkpr_protocol::roles::RoleRequest::Activity { .. }
            }
        ),
        "role approval activity requires an event-capable attachment"
    );
    if let Operation::Notifications { request } = &operation {
        request.validate()?;
        ensure!(
            !request.host_only(),
            "notification policy writes require an explicit host control socket"
        );
    }
    Ok(operation)
}

fn emit(output: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn error_value(error: &anyhow::Error) -> Value {
    json!({
        "ok":false,
        "error":format!("{error:#}"),
        "outcome_unknown":bkpr_client::transport::outcome_unknown(error),
        "replayed":false,
    })
}

fn emit_result(output: &mut impl Write, result: Result<Value>) -> Result<()> {
    match result {
        Ok(value) => emit(output, &json!({"ok":true, "result":value})),
        Err(error) => {
            emit(output, &error_value(&error))?;
            Err(error)
        }
    }
}

fn dispatch_line(
    output: &mut impl Write,
    line: &[u8],
    dispatch: &mut impl FnMut(Operation) -> Result<Value>,
) -> Result<()> {
    let result = parse_operation(line).and_then(dispatch);
    // One operation failure does not erase the attachment or hide subsequent results.
    // Unknown outcomes remain unknown; no retry path exists here.
    let value = match result {
        Ok(value) => json!({"ok":true, "result":value}),
        Err(error) => error_value(&error),
    };
    emit(output, &value)
}

fn run_console(
    input: &mut (impl Read + AsRawFd),
    output: &mut impl Write,
    info: &SessionInfo,
    lifetime_fd: RawFd,
    mut lifecycle: impl FnMut() -> Result<Lifecycle>,
    mut dispatch: impl FnMut(Operation) -> Result<Value>,
) -> Result<()> {
    emit(output, &json!({"event":"connected", "session":info}))?;
    let mut line = Vec::new();
    let mut chunk = [0_u8; INPUT_CHUNK_BYTES];
    loop {
        if report_retirement(output, lifecycle()?)? {
            return Ok(());
        }
        let mut descriptors = [
            libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: lifetime_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, -1) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("waiting for remote console input");
        }
        ensure!(
            descriptors
                .iter()
                .all(|descriptor| descriptor.revents & libc::POLLNVAL == 0),
            "remote console input or lifetime descriptor is invalid"
        );
        if descriptors[1].revents != 0 {
            // Consume revocation before any simultaneously readable user input.
            continue;
        }
        let count = match input.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("reading remote console input"),
        };
        if count == 0 {
            if !line.is_empty() {
                dispatch_line(output, &line, &mut dispatch)?;
            }
            return Ok(());
        }
        for bytes in chunk[..count].split_inclusive(|byte| *byte == b'\n') {
            let terminated = bytes.last() == Some(&b'\n');
            let bytes = if terminated {
                &bytes[..bytes.len() - 1]
            } else {
                bytes
            };
            if bytes.len() > MAX_OPERATION_BYTES.saturating_sub(line.len()) {
                let error = anyhow::anyhow!("Operation JSON exceeds the 8 MiB limit");
                emit(output, &error_value(&error))?;
                return Err(error);
            }
            line.extend_from_slice(bytes);
            if terminated {
                // A takeover between buffered lines must not deliver stale queued input.
                if report_retirement(output, lifecycle()?)? {
                    return Ok(());
                }
                dispatch_line(output, &line, &mut dispatch)?;
                line.clear();
            }
        }
    }
}

fn report_retirement(output: &mut impl Write, lifecycle: Lifecycle) -> Result<bool> {
    match lifecycle {
        Lifecycle::Active => Ok(false),
        Lifecycle::Detached { reason } => {
            emit(output, &json!({"event":"detached", "reason":reason}))?;
            Ok(true)
        }
        Lifecycle::TransportClosed => anyhow::bail!("remote transport closed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::PaneRequest;
    use std::{net::Shutdown, os::unix::net::UnixStream};

    fn info() -> SessionInfo {
        SessionInfo {
            name: "remote / λ".into(),
            session_id: "logical".into(),
            daemon_id: "birth".into(),
            session_instance_id: "instance".into(),
        }
    }

    fn console_input(bytes: &[u8]) -> UnixStream {
        let (input, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(bytes).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        input
    }

    fn records(output: Vec<u8>) -> Vec<Value> {
        std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn remote_tui_selection_is_literal_and_does_not_resolve_local_session_paths() {
        let directory = tempfile::tempdir().unwrap();
        let helper = directory.path().join("absent remote root/bin/bkpr");
        let matches = crate::cli::parse([
            "bkpr".into(),
            "-r".into(),
            "user@alias".into(),
            "-s".into(),
            "a / λ".into(),
            "--remote-bkpr-bin".into(),
            helper.clone().into_os_string(),
            "--ssh-config".into(),
            "relative ssh/config".into(),
            "-A".into(),
            "-d".into(),
        ])
        .unwrap();
        let crate::cli::TuiTarget::Remote { host, name } =
            crate::cli::tui_targets(&matches).unwrap().remove(0)
        else {
            panic!("expected remote target")
        };
        let selected = tui_target(&matches, host, name);
        assert_eq!(selected.destination, "user@alias");
        assert_eq!(selected.session_name, "a / λ");
        assert_eq!(selected.helper, Some(helper));
        assert_eq!(
            selected.ssh_config,
            Some(PathBuf::from("relative ssh/config"))
        );
        assert!(selected.forward_agent);
        assert!(selected.detach_others);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn console_keeps_state_and_preserves_raw_native_input_without_replay() {
        let mut input = console_input(concat!(
            "{\"op\":\"inspect\"}\n",
            "not json\n",
            "{\"op\":\"pane\",\"pane_id\":\"p\",\"request\":{\"op\":\"input\",\"view_id\":\"v\",\"data\":[0,255,27,10]}}\n",
            "{\"op\":\"inspect\"}",
        ).as_bytes());
        let mut output = Vec::new();
        let mut calls = 0;
        let mut received = Vec::new();
        run_console(
            &mut input,
            &mut output,
            &info(),
            -1,
            || Ok(Lifecycle::Active),
            |operation| {
                calls += 1;
                match operation {
                    Operation::Inspect => Ok(json!({"operations":calls})),
                    Operation::Pane {
                        pane_id,
                        request: PaneRequest::Input { view_id, data },
                    } => {
                        assert_eq!((pane_id.as_str(), view_id.as_str()), ("p", "v"));
                        received.extend(data);
                        let (mut stream, peer) = UnixStream::pair().unwrap();
                        drop(peer);
                        bkpr_client::transport::checked_stream(&mut stream, Operation::Shutdown)
                    }
                    _ => panic!("unexpected operation"),
                }
            },
        )
        .unwrap();
        assert_eq!(received, [0, 255, 27, 10]);
        assert_eq!(calls, 3);
        let rows = records(output);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["session"], serde_json::to_value(info()).unwrap());
        assert_eq!(rows[1]["result"]["operations"], 1);
        assert_eq!(rows[2]["ok"], false);
        assert_eq!(rows[2]["outcome_unknown"], false);
        assert_eq!(rows[3]["ok"], false);
        assert_eq!(rows[3]["outcome_unknown"], true);
        assert_eq!(rows[3]["replayed"], false);
        assert_eq!(rows[4]["result"]["operations"], 3);
    }

    #[test]
    fn console_rejects_authority_envelopes_before_dispatch() {
        let mut input = console_input(
            concat!(
                "{\"op\":\"client_register\",\"session_id\":\"s\",\"daemon_id\":\"d\",\"session_instance_id\":\"i\"}\n",
                "{\"op\":\"client_activate\",\"detach_others\":true,\"agent_socket\":null}\n",
                "{\"op\":\"harness_begin\",\"kind\":\"omp\"}\n",
                "{\"op\":\"client_detach\"}\n",
                "{\"op\":\"roles\",\"request\":{\"method\":\"activity\",\"eligible\":true}}\n",
            )
            .as_bytes(),
        );
        let mut output = Vec::new();
        run_console(
            &mut input,
            &mut output,
            &info(),
            -1,
            || Ok(Lifecycle::Active),
            |_| panic!("authority operation reached native dispatch"),
        )
        .unwrap();
        let rows = records(output);
        assert_eq!(rows.len(), 6);
        assert!(
            rows[1..]
                .iter()
                .all(|row| row["ok"] == false && row["outcome_unknown"] == false)
        );
    }

    #[test]
    fn takeover_discards_already_buffered_following_operations() {
        let mut input = console_input(b"{\"op\":\"inspect\"}\n{\"op\":\"shutdown\"}\n");
        let mut output = Vec::new();
        let calls = std::cell::Cell::new(0);
        run_console(
            &mut input,
            &mut output,
            &info(),
            -1,
            || {
                Ok(if calls.get() == 0 {
                    Lifecycle::Active
                } else {
                    Lifecycle::Detached {
                        reason: "takeover".into(),
                    }
                })
            },
            |_| {
                calls.set(calls.get() + 1);
                Ok(json!({"observed":true}))
            },
        )
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(records(output).last().unwrap()["event"], "detached");
    }

    #[test]
    fn lifecycle_wakes_the_console_while_stdin_remains_open_and_silent() {
        let (mut input, _stdin_writer) = UnixStream::pair().unwrap();
        let (lifetime, mut notifier) = UnixStream::pair().unwrap();
        notifier.write_all(b"x").unwrap();
        let checks = std::cell::Cell::new(0);
        let mut output = Vec::new();
        run_console(
            &mut input,
            &mut output,
            &info(),
            lifetime.as_raw_fd(),
            || {
                let previous = checks.get();
                checks.set(previous + 1);
                Ok(if previous == 0 {
                    Lifecycle::Active
                } else {
                    Lifecycle::Detached {
                        reason: "takeover".into(),
                    }
                })
            },
            |_| panic!("lifecycle revocation must not dispatch an operation"),
        )
        .unwrap();
        let rows = records(output);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["event"], "detached");
    }

    #[test]
    fn eof_does_not_dispatch_or_stop_a_remote_session() {
        let mut input = console_input(b"");
        let mut output = Vec::new();
        run_console(
            &mut input,
            &mut output,
            &info(),
            -1,
            || Ok(Lifecycle::Active),
            |_| panic!("EOF must not become a native operation"),
        )
        .unwrap();
        assert_eq!(records(output).len(), 1);
    }

    #[test]
    fn unexpected_transport_loss_is_not_reported_as_successful_detachment() {
        let mut input = console_input(b"{\"op\":\"shutdown\"}\n");
        let mut output = Vec::new();
        let result = run_console(
            &mut input,
            &mut output,
            &info(),
            -1,
            || Ok(Lifecycle::TransportClosed),
            |_| panic!("transport loss must not dispatch queued operations"),
        );
        assert!(result.is_err());
        assert!(records(output).iter().all(|row| row["event"] != "detached"));
    }

    #[test]
    fn absent_named_target_is_read_only_and_never_bootstrapped() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        let state = directory.path().join("state");
        let paths = crate::session::LocalPaths {
            socket: runtime.join("hash/s"),
            state_root: state.join("hash"),
            name: Some(info().name.clone()),
            host: Some(crate::session::HostPaths {
                socket: runtime.join("d"),
                state_root: state.clone(),
            }),
        };
        assert!(resolve_paths(paths, None, &CancellationToken::new(), None).is_err());
        assert!(!runtime.exists());
        assert!(!state.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn helper_admits_compatible_hello_and_requested_forwarding_before_bootstrap() {
        let mut hello = Hello {
            session_name: info().name,
            native_family: bkpr_protocol::PROTOCOL_VERSION + 1,
            required_capabilities: 0,
            connection_nonce: [1; 32],
            forward_agent: true,
        };
        let size = Some(Size {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        });
        let cancellation = CancellationToken::new();
        let error = resolve_helper(&hello, size, &cancellation, || {
            panic!("an incompatible hello must not look up the agent socket")
        })
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("unsupported remote native wire family")
        );
        hello.native_family = bkpr_protocol::PROTOCOL_VERSION;
        let error = resolve_helper(&hello, size, &cancellation, || None)
            .err()
            .unwrap();
        assert!(error.to_string().contains("provided no SSH_AUTH_SOCK"));
    }

    #[test]
    fn forwarding_requires_an_actual_owned_remote_socket_not_a_file_or_alias() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink, net::UnixListener};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory
            .path()
            .join(std::ffi::OsString::from_vec(b"agent-\xff".to_vec()));
        let _listener = UnixListener::bind(&socket).unwrap();
        validate_agent_socket(&socket).unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, b"not an agent").unwrap();
        assert!(validate_agent_socket(&file).is_err());
        let alias = directory.path().join("alias");
        symlink(&socket, &alias).unwrap();
        assert!(validate_agent_socket(&alias).is_err());
        assert!(validate_agent_socket(std::path::Path::new("relative-agent")).is_err());
    }

    #[test]
    fn bounded_lines_fail_without_dispatching_an_oversized_operation() {
        assert!(parse_operation(&vec![b' '; MAX_OPERATION_BYTES + 1]).is_err());
        // Decode native Shutdown normally; the managed native dispatcher rejects it.
        assert!(matches!(
            parse_operation(b"{\"op\":\"shutdown\"}").unwrap(),
            Operation::Shutdown
        ));
    }

    #[test]
    fn notification_console_accepts_session_reads_but_not_host_policy_writes() {
        for method in ["policy_get", "health"] {
            let bytes = serde_json::to_vec(
                &serde_json::json!({"op":"notifications","request":{"method":method}}),
            )
            .unwrap();
            assert!(parse_operation(&bytes).is_ok());
        }
        for method in ["inspect", "subscribe"] {
            let mut request = serde_json::json!({
                "method":method,
                "query":{"scope":{},"kinds":[],"limit":64},
                "after":null
            });
            if method == "subscribe" {
                request["wait_ms"] = serde_json::json!(5000);
            }
            let bytes =
                serde_json::to_vec(&serde_json::json!({"op":"notifications","request":request}))
                    .unwrap();
            assert!(parse_operation(&bytes).is_ok());
        }
        assert!(parse_operation(br#"{"op":"notifications","request":{"method":"policy_set","policy":{"scope":{},"kinds":["attention","error"]}}}"#).is_err());
        assert!(parse_operation(br#"{"op":"notifications","request":{"method":"inspect","query":{"scope":{},"kinds":[],"limit":0},"after":null}}"#).is_err());
        assert!(parse_operation(br#"{"op":"notifications","request":{"method":"subscribe","query":{"scope":{},"kinds":[],"limit":1},"after":null,"wait_ms":5001}}"#).is_err());
    }
}
