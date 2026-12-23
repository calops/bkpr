//! Launch-private tool relay and native future-turn queue. Never holds native model credentials.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bkpr_protocol::{AgentRequest, CaptureEvent, Operation, Payload};
use parking_lot::{Condvar, Mutex};
use serde_json::{Value, json};

use super::super::agent::file_relay;
use super::super::{Capture, NativeWake, scrub};
#[path = "codex_peer.rs"]
mod peer;

const MAX_FRAME: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const MAX_CLIENTS: usize = 8;

#[derive(Default)]
struct Calls {
    state: Mutex<CallState>,
}
#[derive(Default)]
struct CallState {
    stopped: bool,
    streams: BTreeMap<RawFd, UnixStream>,
}
struct ActiveCall<'a> {
    calls: &'a Calls,
    id: RawFd,
}
impl Calls {
    fn track(&self, stream: &UnixStream) -> Result<ActiveCall<'_>> {
        let mut state = self.state.lock();
        ensure!(
            !state.stopped,
            "Codex communications have stopped before dispatch"
        );
        let id = stream.as_raw_fd();
        state.streams.insert(id, stream.try_clone()?);
        Ok(ActiveCall { calls: self, id })
    }
    fn cancel(&self, stop: bool) {
        let mut state = self.state.lock();
        state.stopped |= stop;
        for stream in state.streams.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
    fn stopped(&self) -> bool {
        self.state.lock().stopped
    }
}
impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.calls.state.lock().streams.remove(&self.id);
    }
}

struct Authority {
    socket: PathBuf,
    launch_id: String,
    token: String,
    calls: Arc<Calls>,
}
impl Authority {
    fn from_capture(capture: &Capture, calls: Arc<Calls>) -> Self {
        Self {
            socket: capture.socket.clone(),
            launch_id: capture.grant.launch_id.clone(),
            token: capture.grant.token.clone(),
            calls,
        }
    }
    fn request(&self, value: Value) -> Result<Value> {
        self.request_selected(value, None)
    }
    fn request_selected(
        &self,
        value: Value,
        selection: Option<(&Selection, u64)>,
    ) -> Result<Value> {
        super::super::agent::resolve_request(value)?.dispatch(
            |request| self.native_request(request, selection),
            |_| anyhow::bail!("file operations must run in the calling MCP process"),
        )
    }
    fn native_request(
        &self,
        request: AgentRequest,
        selection: Option<(&Selection, u64)>,
    ) -> Result<Payload> {
        let subscription = matches!(request, AgentRequest::ReceiverSubscribe { .. });
        let mut stream = self.open_native(if subscription { 30 } else { 15 })?;
        // Selection and registration share an ordering: a newer selection closes every old
        // outstanding stream, and an old worker cannot subsequently insert another wait.
        let selected = selection.map(|(selection, revision)| (selection.state.lock(), revision));
        if let Some((state, revision)) = &selected {
            ensure!(
                !state.stopped && state.revision == *revision,
                "Codex receiver selection changed before dispatch"
            );
        }
        let _active = self.calls.track(&stream)?;
        drop(selected);
        bkpr_client::transport::checked_stream_payload(&mut stream, self.operation(request))
            .map_err(|error| super::super::sanitize_request_error(error, &self.token))
    }

    fn open_native(&self, response_seconds: u64) -> Result<UnixStream> {
        let stream = super::super::connect_private_socket(&self.socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(response_seconds)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(stream)
    }

    fn operation(&self, request: AgentRequest) -> Operation {
        Operation::Agent {
            launch_id: self.launch_id.clone(),
            token: self.token.clone(),
            guard: None,
            request,
        }
    }
    fn diagnostic(&self, message: &str) {
        let _ = (|| -> Result<()> {
            let mut stream = UnixStream::connect(&self.socket)?;
            stream.set_read_timeout(Some(Duration::from_secs(15)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            let _active = self.calls.track(&stream)?;
            bkpr_client::transport::checked_stream(
                &mut stream,
                Operation::HarnessEvent {
                    launch_id: self.launch_id.clone(),
                    token: self.token.clone(),
                    event: CaptureEvent::Error {
                        message: message.to_owned(),
                    },
                },
            )?;
            Ok(())
        })();
    }
}

pub(super) struct Relay {
    pub socket: PathBuf,
    pub token: String,
    calls: Arc<Calls>,
    worker: Option<JoinHandle<()>>,
}
impl Relay {
    pub fn start(capture: &Capture, runtime: &Path) -> Result<Self> {
        let mut entropy = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut entropy)?;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut token = String::with_capacity(64);
        for byte in entropy {
            token.push(HEX[(byte >> 4) as usize] as char);
            token.push(HEX[(byte & 15) as usize] as char);
        }
        let socket = runtime.join("agent.sock");
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        let calls = Arc::new(Calls::default());
        let authority = Arc::new(Authority::from_capture(capture, Arc::clone(&calls)));
        let secret: Arc<str> = Arc::from(token.as_str());
        let control = Arc::clone(&calls);
        let root = Arc::new(peer::Root::current()?);
        let worker = thread::spawn(move || {
            let mut clients: Vec<JoinHandle<()>> = Vec::new();
            while !control.stopped() {
                // Blocking accept is woken explicitly on shutdown. No timer adds latency to tools.
                let (stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if control.stopped() {
                    break;
                }
                let mut index = 0;
                while index < clients.len() {
                    if clients[index].is_finished() {
                        let _ = clients.swap_remove(index).join();
                    } else {
                        index += 1;
                    }
                }
                if clients.len() >= MAX_CLIENTS {
                    continue;
                }
                let authority = Arc::clone(&authority);
                let secret = Arc::clone(&secret);
                let root = Arc::clone(&root);
                clients.push(thread::spawn(move || {
                    let _ = serve(stream, &secret, &authority, &root);
                }));
            }
            control.cancel(true);
            for client in clients {
                let _ = client.join();
            }
        });
        Ok(Self {
            socket,
            token,
            calls,
            worker: Some(worker),
        })
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.calls.cancel(true);
        // Wake a blocked accept after closing client and backend requests before joining.
        let _ = UnixStream::connect(&self.socket);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn validate_envelope<'a>(value: &'a Value, secret: &str) -> Result<&'a Value> {
    ensure!(
        value["token"].as_str() == Some(secret),
        "private agent relay authorization failed"
    );
    let request = value
        .get("request")
        .context("missing private agent request")?;
    let method = request["method"]
        .as_str()
        .context("missing private request method")?;
    ensure!(
        method == file_relay::METHOD || super::super::agent::public_tool(method),
        "native tools cannot mutate capture bindings or receiver authority"
    );
    super::super::agent::validate_control_request(request)?;
    Ok(request)
}

fn serve(
    mut stream: UnixStream,
    secret: &str,
    authority: &Authority,
    root: &peer::Root,
) -> Result<()> {
    let peer = peer::Peer::authenticate(&stream)?;
    peer.validate(root)?;
    let _active = authority.calls.track(&stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let bytes = {
        let mut bytes = Vec::new();
        let mut reader = BufReader::new(&stream);
        (&mut reader)
            .take(MAX_FRAME as u64 + 1)
            .read_until(b'\n', &mut bytes)?;
        ensure!(
            bytes.len() <= MAX_FRAME && bytes.ends_with(b"\n") && reader.buffer().is_empty(),
            "invalid bounded agent relay frame"
        );
        bytes
    };
    let mut admitted = None;
    let result = (|| {
        let value = super::super::agy::strict_json(&bytes)?;
        let request = validate_envelope(&value, secret)?;
        peer.validate(root)?;
        if request["method"] == file_relay::METHOD {
            let request = file_relay::parse(request, secret)?;
            let kind = file_relay::ReplyKind::for_request(&request)?;
            let mut native = authority.open_native(15)?;
            let active = authority.calls.track(&native)?;
            let operation = authority.operation(AgentRequest::Channels {
                request: Box::new(request),
            });
            let payload = bkpr_client::transport::file_admission(&mut native, None, operation)
                .map_err(|error| super::super::sanitize_request_error(error, &authority.token))?;
            let (value, pass) = kind.reply(payload)?;
            if pass {
                admitted = Some((active, native));
            }
            return Ok(value);
        }
        authority.request(request.clone())
    })();
    drop(bytes);
    let value = match result {
        Ok(value) => json!({"result":value}),
        Err(error) => json!({
            "error":format!("{error:#}").replace(secret, "[REDACTED]"),
            "outcome_unknown":super::super::outcome_unknown(&error),
        }),
    };
    let bytes = serde_json::to_vec(&value)?;
    ensure!(
        bytes.len() < MAX_RESPONSE,
        "agent relay response exceeds frame limit"
    );
    stream.write_all(&bytes)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    if let Some((_, native)) = &admitted {
        let lease = peer.hold_upload_lease(&stream, || {
            file_relay::pass_stream(&stream, native, || peer.validate(root))
        });
        // Closing only our descriptor would leave the transferred descriptor alive.
        let _ = native.shutdown(Shutdown::Both);
        lease?;
    }
    Ok(())
}

#[derive(Default)]
struct Selection {
    state: Mutex<Selected>,
    changed: Condvar,
}
#[derive(Default)]
struct Selected {
    session: Option<String>,
    revision: u64,
    stopped: bool,
}
pub(super) struct Receiver {
    selection: Arc<Selection>,
    calls: Arc<Calls>,
    worker: Option<JoinHandle<()>>,
}
impl Receiver {
    pub fn start(capture: &Capture, program: &Path, endpoint: &str, pid: u32) -> Self {
        let calls = Arc::new(Calls::default());
        let authority = Authority::from_capture(capture, Arc::clone(&calls));
        let selection = Arc::new(Selection::default());
        let selected = Arc::clone(&selection);
        let program = program.to_owned();
        let endpoint = endpoint.to_owned();
        let worker = thread::spawn(move || {
            if let Err(error) = receive(&authority, &selected, &program, &endpoint, pid)
                && !selected.state.lock().stopped
            {
                authority.diagnostic(&format!(
                    "Codex native notification receiver stopped: {error:#}"
                ));
            }
        });
        Self {
            selection,
            calls,
            worker: Some(worker),
        }
    }
    pub fn select(&self, session: &str, bind: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut state = self.selection.state.lock();
        bind()?;
        if state.session.as_deref() != Some(session) {
            state.revision = state
                .revision
                .checked_add(1)
                .context("Codex selection revision exhausted")?;
            state.session = Some(session.to_owned());
            self.calls.cancel(false);
            self.selection.changed.notify_all();
        }
        Ok(())
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.selection.state.lock();
        state.stopped = true;
        self.calls.cancel(true);
        self.selection.changed.notify_all();
        drop(state);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn receiver_request(
    authority: &Authority,
    selection: &Selection,
    revision: u64,
    request: Value,
) -> Result<Value> {
    super::super::agent::retry_busy(|| {
        authority.request_selected(request.clone(), Some((selection, revision)))
    })
}

fn receive(
    authority: &Authority,
    selection: &Selection,
    program: &Path,
    endpoint: &str,
    pid: u32,
) -> Result<()> {
    let mut registered: Option<(u64, String)> = None;
    loop {
        let mut state = selection.state.lock();
        while !state.stopped && state.session.is_none() {
            selection.changed.wait(&mut state);
        }
        if state.stopped {
            return Ok(());
        }
        let session = state.session.clone().expect("selected session");
        let revision = state.revision;
        drop(state);
        let result = (|| -> Result<()> {
            if registered
                .as_ref()
                .is_none_or(|(bound, _)| *bound != revision)
            {
                let value = receiver_request(
                    authority,
                    selection,
                    revision,
                    json!({"method":"receiver_register", "session_id":session,
                    "mode":"future_turn", "pid":pid}),
                )?;
                registered = Some((
                    revision,
                    value["receiver_id"]
                        .as_str()
                        .context("Codex receiver registration lacks identity")?
                        .to_owned(),
                ));
            }
            let receiver = &registered.as_ref().expect("registered receiver").1;
            let event = receiver_request(
                authority,
                selection,
                revision,
                json!({"method":"receiver_subscribe", "receiver_id":receiver,
                "wait_ms":25000}),
            )?;
            let notification = event
                .get("notification")
                .context("invalid Codex subscription response")?;
            if notification.is_null() {
                return Ok(());
            }
            let id = notification["notification_id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
                .context("invalid Codex notification identity")?;
            let generation = notification["generation"]
                .as_u64()
                .context("invalid Codex notification generation")?;
            ensure!(
                notification["session_id"] == session && notification["mode"] == "future_turn",
                "Codex notification does not match native future-turn receiver"
            );
            if receiver_request(
                authority,
                selection,
                revision,
                json!({"method":"wake_validate", "receiver_id":receiver,
                "notification_id":id,"generation":generation}),
            )?["current"]
                != true
            {
                return Ok(());
            }
            let outcome = queue(
                program,
                endpoint,
                &session,
                &NativeWake::parse(notification)?.text(),
                selection,
                revision,
            );
            receiver_request(
                authority,
                selection,
                revision,
                json!({"method":"wake_outcome", "receiver_id":receiver,
                "notification_id":id,"generation":generation,"outcome":outcome}),
            )?;
            Ok(())
        })();
        let state = selection.state.lock();
        if state.stopped {
            return Ok(());
        }
        if state.revision != revision {
            continue;
        } // Explicit replacement, not replay of old work.
        drop(state);
        result?;
    }
}

fn queue(
    program: &Path,
    endpoint: &str,
    session: &str,
    hint: &str,
    selection: &Selection,
    revision: u64,
) -> Value {
    let dispatched = (|| -> Result<_> {
        let socket = endpoint
            .strip_prefix("unix://")
            .context("Codex queue endpoint is not local")?;
        super::validate_endpoint(Path::new(socket))?;
        ensure!(
            program.is_absolute(),
            "Codex queue executable must be absolute"
        );
        let mut command = Command::new(program);
        scrub(&mut command);
        let state = selection.state.lock();
        ensure!(
            !state.stopped
                && state.revision == revision
                && state.session.as_deref() == Some(session),
            "Codex native selection changed before queue dispatch"
        );
        // Binding changes and dispatch are ordered under this guard; the native call itself
        // always targets the immutable selected thread, never a focus-dependent recipient.
        let child = command
            .args([
                "queue",
                "--remote",
                endpoint,
                "--thread",
                session,
                "--message",
                hint,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        drop(state);
        Ok(child)
    })();
    let mut child = match dispatched {
        Ok(child) => child,
        Err(_) => return json!({"state":"failed","reason":"native_queue_not_dispatched"}),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return json!({"state":"accepted"}),
            Ok(Some(_)) => {
                return json!({"state":"unknown","reason":"native_queue_exited_after_dispatch"});
            }
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return json!({"state":"unknown","reason":"native_queue_wait_failed"});
            }
        }
        let mut state = selection.state.lock();
        if state.stopped || state.revision != revision || Instant::now() >= deadline {
            drop(state);
            let _ = child.kill();
            let _ = child.wait();
            return json!({"state":"unknown","reason":"native_queue_dispatch_interrupted"});
        }
        // Only an actually running native queue subprocess is sampled; selection/shutdown
        // wake immediately and there is no receiver or tool-accept idle timer.
        selection
            .changed
            .wait_for(&mut state, Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_client::channel_files::{Source, TransferClient, UploadMetadata};
    use bkpr_protocol::{
        CaptureGrant, HarnessKind, Response, bulk,
        channels::{
            AttachmentDescriptor, AttachmentFile, AttachmentFileSpec, AttachmentId,
            AttachmentMediaType, ChannelId, ChannelRequest, ChannelResponse,
        },
        wire,
    };
    use std::{cell::OnceCell, fmt::Write as _, sync::atomic::AtomicBool};
    use tokio_util::sync::CancellationToken;

    fn file_fixture() -> Result<(tempfile::TempDir, UnixListener, Relay)> {
        let directory = tempfile::tempdir()?;
        let socket = directory.path().join("native.sock");
        let listener = UnixListener::bind(&socket)?;
        let capture = Capture {
            grant: CaptureGrant {
                launch_id: "fixture-launch".into(),
                token: "fixture-capture-credential".into(),
                pane_id: "fixture-pane".into(),
                kind: HarnessKind::Codex,
            },
            program: "/unused/bkpr".into(),
            socket,
            revoke_on_drop: false,
            ended: AtomicBool::new(false),
        };
        let relay = Relay::start(&capture, directory.path())?;
        Ok((directory, listener, relay))
    }

    fn read_admission(listener: &UnixListener) -> Result<(UnixStream, ChannelRequest)> {
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        ensure!(
            unsafe { libc::poll(&mut ready, 1, 5_000) } == 1 && ready.revents & libc::POLLIN != 0,
            "fixture native admission did not arrive"
        );
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let bytes = wire::read_frame(&mut stream, wire::Kind::Request, 16 * 1024)?;
        let Operation::Agent {
            launch_id,
            token,
            guard: None,
            request: AgentRequest::Channels { request },
        } = wire::decode_request(&bytes)?.operation
        else {
            anyhow::bail!("fixture expected the supervisor's native file admission");
        };
        assert_eq!(launch_id, "fixture-launch");
        assert_eq!(token, "fixture-capture-credential");
        Ok((stream, *request))
    }

    fn reply_fixture(stream: &mut UnixStream, payload: Payload) -> Result<()> {
        let mut codec = wire::Codec::new();
        let bytes = codec.encode_response(&Response {
            version: bkpr_protocol::PROTOCOL_VERSION,
            ok: true,
            result: Some(payload),
            error: None,
            failure: None,
        })?;
        wire::write_frame(stream, wire::Kind::Response, bytes)
    }

    #[test]
    fn authenticated_file_relay_drains_receipt_after_fin_and_cancellation() -> Result<()> {
        const BODY: &[u8] = b"fixture file contents";
        let (directory, listener, relay) = file_fixture()?;
        let source_path = directory.path().join("sample.txt");
        let host_path = directory.path().join("committed");
        fs::write(&source_path, BODY)?;
        let mut source = Source::open(&source_path)?;
        let cancel = CancellationToken::new();
        thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| -> Result<()> {
                let (mut native, request) = read_admission(&listener)?;
                let ChannelRequest::BeginFile {
                    channel_id,
                    key,
                    spec,
                } = request
                else {
                    anyhow::bail!("fixture expected an upload");
                };
                assert_eq!(channel_id.as_ref(), "fixture-channel");
                assert_eq!(key, "fixture-transfer");
                assert_eq!(spec.display_name, "sample.txt");
                assert_eq!(spec.byte_len, BODY.len() as u64);
                reply_fixture(&mut native, bulk::Admission::Ready.into_payload())?;
                let mut stored = Vec::new();
                let digest = bulk::receive(&mut native, &mut stored, spec.byte_len)?;
                assert_eq!(stored.as_slice(), BODY);
                fs::write(&host_path, &stored)?;
                let mut sha256 = String::with_capacity(64);
                for byte in digest {
                    write!(sha256, "{byte:02x}")?;
                }
                cancel.cancel();
                reply_fixture(
                    &mut native,
                    Payload::Channels(ChannelResponse::AttachmentResolved {
                        attachment: AttachmentDescriptor {
                            id: AttachmentId("fixture-attachment".into()),
                            media_type: AttachmentMediaType::File,
                            alt_text: spec.alt_text,
                            byte_len: stored.len() as u32,
                            file: Some(AttachmentFile {
                                session_id: "fixture-session".into(),
                                host_path: host_path.clone(),
                                display_name: spec.display_name,
                                mime_type: spec.mime_type,
                                sha256,
                                download_only: spec.download_only,
                            }),
                        },
                    }),
                )
            });
            let attachment = {
                let lease = OnceCell::new();
                TransferClient::Relay {
                    connect: &|request| {
                        file_relay::connect(&relay.socket, &relay.token, request, &cancel, &lease)
                    },
                }
                .upload(
                    &ChannelId("fixture-channel".into()),
                    "fixture-transfer",
                    &mut source,
                    UploadMetadata {
                        display_name: "sample.txt",
                        media_type: "text/plain",
                        alt_text: None,
                    },
                    &cancel,
                    |_| {},
                )
            };
            worker.join().unwrap()?;
            let attachment = attachment?;
            assert_eq!(attachment.id.as_ref(), "fixture-attachment");
            let artifact = attachment.file.context("receipt omitted artifact")?;
            assert_eq!(artifact.host_path, host_path);
            assert_eq!(fs::read(artifact.host_path)?.as_slice(), BODY);
            Ok(())
        })
    }

    #[test]
    fn authenticated_file_relay_revokes_the_handoff_on_disconnect_or_shutdown() -> Result<()> {
        for stop_relay in [false, true] {
            let (_directory, listener, relay) = file_fixture()?;
            thread::scope(|scope| -> Result<()> {
                let worker = scope.spawn(|| -> Result<UnixStream> {
                    let (mut native, request) = read_admission(&listener)?;
                    assert!(matches!(request, ChannelRequest::BeginFile { .. }));
                    reply_fixture(&mut native, bulk::Admission::Ready.into_payload())?;
                    Ok(native)
                });
                let lease = OnceCell::new();
                let (mut data, _) = file_relay::connect(
                    &relay.socket,
                    &relay.token,
                    ChannelRequest::BeginFile {
                        channel_id: ChannelId("fixture-channel".into()),
                        key: "fixture-transfer".into(),
                        spec: AttachmentFileSpec {
                            display_name: "sample.txt".into(),
                            mime_type: "text/plain".into(),
                            byte_len: 1,
                            download_only: false,
                            alt_text: None,
                        },
                    },
                    &CancellationToken::new(),
                    &lease,
                )?;
                let mut native = worker.join().unwrap()?;
                data.set_read_timeout(Some(Duration::from_secs(5)))?;
                if stop_relay {
                    let (done, stopped) = std::sync::mpsc::channel();
                    scope.spawn(move || {
                        drop(relay);
                        let _ = done.send(());
                    });
                    let result = stopped.recv_timeout(Duration::from_secs(5));
                    if result.is_ok() {
                        assert_eq!(native.read(&mut [0])?, 0);
                    }
                    drop(lease);
                    result?;
                } else {
                    drop(lease);
                    assert_eq!(native.read(&mut [0])?, 0);
                }
                assert_eq!(data.read(&mut [0])?, 0);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn authenticated_file_relay_bounds_native_admission_replies() -> Result<()> {
        let (_directory, listener, relay) = file_fixture()?;
        thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| -> Result<()> {
                let (mut native, request) = read_admission(&listener)?;
                assert!(matches!(request, ChannelRequest::FileStatus { .. }));
                let frame = wire::encode_frame(wire::Kind::Response, &[0; 32 * 1024])?;
                native.write_all(&frame[..wire::HEADER_LEN])?;
                Ok(())
            });
            let lease = OnceCell::new();
            let result = file_relay::connect(
                &relay.socket,
                &relay.token,
                ChannelRequest::FileStatus {
                    channel_id: ChannelId("fixture-channel".into()),
                    key: "fixture-transfer".into(),
                },
                &CancellationToken::new(),
                &lease,
            );
            worker.join().unwrap()?;
            let error = result.err().context("oversized admission was accepted")?;
            assert!(super::super::super::outcome_unknown(&error));
            assert!(
                error
                    .to_string()
                    .contains("native frame exceeds payload limit")
            );
            assert!(lease.get().is_none());
            Ok(())
        })
    }

    #[test]
    fn native_tools_cannot_promote_relay_token_to_receiver_or_capture_authority() {
        for method in [
            "receiver_register",
            "receiver_subscribe",
            "wake_validate",
            "wake_outcome",
            "bind",
        ] {
            assert!(
                validate_envelope(
                    &json!({"token":"secret","request":{"method":method}}),
                    "secret"
                )
                .is_err()
            );
        }
        assert!(
            validate_envelope(
                &json!({"token":"wrong","request":{"method":"whoami"}}),
                "secret"
            )
            .is_err()
        );
        assert!(
            validate_envelope(
                &json!({"token":"secret","request":{"method":"whoami"}}),
                "secret"
            )
            .is_ok()
        );
        assert!(
            validate_envelope(
                &json!({"token":"secret","request":{"method":"control","operation":"recovery.list","arguments":{}}}),
                "secret"
            )
            .is_ok()
        );
        for request in [
            json!({"method":"control","operation":"api.schema","arguments":{"operation":"pane.create"}}),
            json!({"method":"control","operation":"pane.read","arguments":{"pane_id":"exact"}}),
            json!({"method":"terminal_input","operation":"input.text","arguments":{"pane_id":"exact","text":"literal"}}),
            json!({"method":"role_request","role":"coordinator"}),
            json!({"method":"role_release","role":"coordinator","grant_id":"tenure"}),
            json!({"method":"role_status","role":"coordinator"}),
            json!({"method":"channel_join","channel_id":"channel","reason":"Taking over"}),
        ] {
            assert!(
                validate_envelope(&json!({"token":"secret","request":request}), "secret").is_ok()
            );
        }
        for request in [
            json!({"method":"control","operation":"shutdown","arguments":{}}),
            json!({"method":"control","operation":"client","arguments":{"authority":{}}}),
            json!({"method":"control","request":{"op":"recovery_list"}}),
            json!({"method":"control","operation":"recovery.list","arguments":{"argv":["/bin/sh"]}}),
            json!({"method":"control","operation":"input.text","arguments":{"pane_id":"pane","text":"unexpected"}}),
            json!({"method":"terminal_input","operation":"recovery.list","arguments":{}}),
            json!({"method":"role_set","role":"coordinator","workspace_id":"workspace"}),
            json!({"method":"role_decide","request_id":"request","approve":true}),
        ] {
            assert!(
                validate_envelope(&json!({"token":"secret","request":request}), "secret").is_err()
            );
        }
    }
    #[test]
    fn invalid_native_queue_endpoint_is_definitely_not_dispatched() {
        let outcome = queue(
            Path::new("/not/executed"),
            "https://remote.invalid",
            "thread",
            "opaque",
            &Selection::default(),
            0,
        );
        assert_eq!(outcome["state"], "failed");
        assert_eq!(outcome["reason"], "native_queue_not_dispatched");
    }
    #[test]
    fn shutdown_cancels_owned_sockets_before_join_and_rejects_late_dispatch() {
        let calls = Arc::new(Calls::default());
        let worker_calls = Arc::clone(&calls);
        let (mut blocked, _peer) = UnixStream::pair().unwrap();
        let (ready_send, ready_receive) = std::sync::mpsc::channel();
        let (done_send, done_receive) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let _active = worker_calls.track(&blocked).unwrap();
            ready_send.send(()).unwrap();
            let result = blocked.read(&mut [0]);
            done_send.send(result).unwrap();
        });
        ready_receive.recv_timeout(Duration::from_secs(2)).unwrap();
        calls.cancel(true);
        let result = done_receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(result, Ok(0)) || result.is_err());
        let (late, _peer) = UnixStream::pair().unwrap();
        assert!(calls.track(&late).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn replacement_cancels_old_subscription_without_stopping_new_dispatch() {
        let calls = Arc::new(Calls::default());
        let receiver = Receiver {
            selection: Arc::new(Selection::default()),
            calls: Arc::clone(&calls),
            worker: None,
        };
        let (mut old, _peer) = UnixStream::pair().unwrap();
        let _old = calls.track(&old).unwrap();
        receiver.select("new-native-thread", || Ok(())).unwrap();
        assert_eq!(old.read(&mut [0]).unwrap(), 0);
        let (new, _peer) = UnixStream::pair().unwrap();
        assert!(calls.track(&new).is_ok());
        let state = receiver.selection.state.lock();
        assert_eq!(state.session.as_deref(), Some("new-native-thread"));
        assert_eq!(state.revision, 1);
    }

    #[test]
    fn receiver_request_retries_typed_busy_then_dispatches_once() -> Result<()> {
        use bkpr_protocol::{RequestFailure, Response, wire};
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir()?;
        let socket = root.path().join("capture.sock");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let server = thread::spawn(move || -> Result<()> {
            let mut codec = wire::Codec::new();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut attempt = 0;
            while attempt < 2 && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                let bytes = wire::read_frame(&mut stream, wire::Kind::Request, wire::MAX_REQUEST)?;
                let request: bkpr_protocol::Request = wire::decode_request(&bytes)?;
                assert!(matches!(
                    request.operation,
                    Operation::Agent {
                        request: AgentRequest::ReceiverRegister { .. },
                        ..
                    }
                ));
                attempt += 1;
                let response = if attempt == 1 {
                    Response {
                        version: bkpr_protocol::PROTOCOL_VERSION,
                        ok: false,
                        result: None,
                        error: Some("channel request capacity exceeded".into()),
                        failure: Some(RequestFailure::Busy {
                            target_id: "channel-requests".into(),
                        }),
                    }
                } else {
                    Response {
                        version: bkpr_protocol::PROTOCOL_VERSION,
                        ok: true,
                        result: Some(json!({"receiver_id":"receiver-1"}).into()),
                        error: None,
                        failure: None,
                    }
                };
                let bytes = codec.encode_response(&response)?;
                wire::write_frame(&mut stream, wire::Kind::Response, bytes)?;
            }
            if attempt != 2 {
                anyhow::bail!("fixture expected two receiver requests, saw {attempt}");
            }
            Ok(())
        });
        let calls = Arc::new(Calls::default());
        let authority = Authority {
            socket,
            launch_id: "launch".into(),
            token: "token".into(),
            calls,
        };
        let selection = Selection::default();
        let result = receiver_request(
            &authority,
            &selection,
            0,
            json!({"method":"receiver_register", "session_id":"native",
                "mode":"future_turn", "pid":1}),
        );
        server
            .join()
            .map_err(|_| anyhow::anyhow!("fixture server panicked"))??;
        assert_eq!(result?["receiver_id"], "receiver-1");
        Ok(())
    }
}
