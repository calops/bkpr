//! Observe the TUI's own native thread selections and prompt submissions, never global notifications.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bkpr_unix::ProcessGroup;
use parking_lot::Mutex;
use serde_json::Value;

use super::approvals::ThreadDefaults;
use crate::harness::codex_usage;

/// Native transport observations share the owned supervisor lifetime.
pub(super) struct Callbacks<'a, F> {
    /// Passive account observation, with backend work off the forwarding thread.
    pub usage: &'a codex_usage::Observer,
    /// Exact native thread-selection and prompt-submission callback.
    pub selected: F,
}

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING_SELECTIONS: usize = 32;
const MAX_CONNECTIONS: usize = 8;
const IO_INTERVAL: Duration = Duration::from_millis(100);

struct Control<'a> {
    usage: &'a codex_usage::Observer,
    stopped: AtomicBool,
    streams: Mutex<BTreeMap<u64, (UnixStream, UnixStream)>>,
}

impl Control<'_> {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        for (client, server) in self.streams.lock().values() {
            let _ = client.shutdown(Shutdown::Both);
            let _ = server.shutdown(Shutdown::Both);
        }
    }

    fn close(&self, connection: u64) {
        if let Some((client, server)) = self.streams.lock().remove(&connection) {
            let _ = client.shutdown(Shutdown::Both);
            let _ = server.shutdown(Shutdown::Both);
        }
    }
}

/// Own the TUI transport until exit; no connection may outlive this launch.
pub(super) fn supervise(
    mut tui: Child,
    listener: UnixListener,
    native_socket: &Path,
    native: &mut ProcessGroup,
    cancelled: &AtomicUsize,
    defaults: Option<&ThreadDefaults<'_>>,
    callbacks: Callbacks<'_, impl FnMut(&str, &str) -> Result<()> + Send>,
) -> Result<ExitStatus> {
    let control = Control {
        usage: callbacks.usage,
        stopped: AtomicBool::new(false),
        streams: Mutex::new(BTreeMap::new()),
    };
    thread::scope(|scope| {
        let control = &control;
        let (send, receive) = mpsc::sync_channel(1);
        let worker = scope.spawn(move || {
            let result = tap(
                listener,
                native_socket,
                control,
                defaults,
                callbacks.selected,
            );
            control.stop();
            let _ = send.send(result);
        });
        let result = (|| {
            let mut disconnected = None;
            loop {
                if cancelled.load(Ordering::Acquire) != 0 {
                    bail!("Codex launch cancelled");
                }
                if native.exited().context("observe Codex app-server exit")? {
                    let status = native.terminate().context("reap Codex app-server")?;
                    bail!("owned Codex app-server exited ({status})");
                }
                if let Some(status) = tui.try_wait().context("wait for Codex TUI")? {
                    return Ok(status);
                }
                match receive.try_recv() {
                    Ok(Err(error)) => return Err(error),
                    Ok(Ok(())) => disconnected = Some(Instant::now()),
                    Err(mpsc::TryRecvError::Disconnected) if disconnected.is_none() => {
                        bail!("Codex native binding worker stopped unexpectedly")
                    }
                    _ => {}
                }
                if disconnected.is_some_and(|at| at.elapsed() > Duration::from_secs(2)) {
                    bail!("Codex TUI did not exit after its native connection closed");
                }
                thread::sleep(Duration::from_millis(25));
            }
        })();
        control.stop();
        if result.is_err() {
            let _ = tui.kill();
            let _ = tui.wait();
        }
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Codex native binding worker panicked"))?;
        result
    })
}

fn tap(
    listener: UnixListener,
    native_socket: &Path,
    control: &Control,
    defaults: Option<&ThreadDefaults<'_>>,
    selected: impl FnMut(&str, &str) -> Result<()> + Send,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    let selections = Mutex::new(Selections::default());
    let selected = Mutex::new(selected);
    thread::scope(|scope| {
        let mut connections: Vec<thread::ScopedJoinHandle<'_, Result<()>>> = Vec::new();
        let mut sequence = 0_u64;
        let result = (|| {
            while !control.stopped.load(Ordering::Acquire) {
                let mut index = 0;
                while index < connections.len() {
                    if connections[index].is_finished() {
                        connections.swap_remove(index).join().map_err(|_| {
                            anyhow::anyhow!("Codex native connection worker panicked")
                        })??;
                    } else {
                        index += 1;
                    }
                }
                match listener.accept() {
                    Ok((client, _)) => {
                        if connections.len() >= MAX_CONNECTIONS {
                            bail!("too many concurrent Codex TUI native connections");
                        }
                        sequence = sequence
                            .checked_add(1)
                            .context("Codex connection sequence exhausted")?;
                        let connection = sequence;
                        let selections = &selections;
                        let selected = &selected;
                        connections.push(scope.spawn(move || {
                            let result = tap_connection(
                                client,
                                native_socket,
                                control,
                                connection,
                                selections,
                                defaults,
                                selected,
                            );
                            control.close(connection);
                            control.usage.disconnected(connection);
                            selections
                                .lock()
                                .pending
                                .retain(|(owner, _), _| *owner != connection);
                            result
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(error) => return Err(error).context("accept Codex TUI native connection"),
                }
            }
            Ok(())
        })();
        control.stop();
        for connection in connections {
            let joined = connection
                .join()
                .map_err(|_| anyhow::anyhow!("Codex native connection worker panicked"))?;
            if result.is_ok() {
                joined?;
            }
        }
        result
    })
}

fn tap_connection(
    client: UnixStream,
    native_socket: &Path,
    control: &Control,
    connection: u64,
    selections: &Mutex<Selections>,
    defaults: Option<&ThreadDefaults<'_>>,
    selected: &Mutex<impl FnMut(&str, &str) -> Result<()> + Send>,
) -> Result<()> {
    let server = UnixStream::connect(native_socket).context("connect owned Codex app-server")?;
    control.usage.connected(connection);
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(IO_INTERVAL))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    }
    {
        let mut streams = control.streams.lock();
        if control.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        streams.insert(connection, (client.try_clone()?, server.try_clone()?));
    }
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let mut client_read = client.try_clone()?;
        let mut server_write = server.try_clone()?;
        let stopped = &stopped;
        let upload = scope.spawn(move || {
            let result = forward(
                &mut client_read,
                &mut server_write,
                stopped,
                true,
                |bytes, unfragmented| {
                    let message: RequestMetadata<'_> =
                        serde_json::from_slice(bytes).context("parse Codex native request")?;
                    control.usage.request(
                        connection,
                        message.method.as_deref(),
                        message.id.as_ref(),
                        message
                            .params
                            .as_ref()
                            .and_then(|params| params.thread_id.as_deref()),
                    );
                    let rewritten =
                        inspect_request(selections, connection, &message, selected, || {
                            if unfragmented
                                && !stopped.load(Ordering::Acquire)
                                && !control.stopped.load(Ordering::Acquire)
                            {
                                defaults.and_then(|defaults| defaults.rewrite(bytes))
                            } else {
                                None
                            }
                        })?;
                    Ok(rewritten.filter(|_| {
                        !stopped.load(Ordering::Acquire) && !control.stopped.load(Ordering::Acquire)
                    }))
                },
            );
            stopped.store(true, Ordering::Release);
            control.close(connection);
            result
        });
        let mut server_read = server;
        let mut client_write = client;
        let download = forward(
            &mut server_read,
            &mut client_write,
            stopped,
            false,
            |bytes, _| {
                control.usage.response(connection, bytes);
                // Hold through binding: newer outgoing selections cannot race a stale response.
                let mut state = selections.lock();
                if !state.pending.keys().any(|(owner, _)| *owner == connection) {
                    return Ok(None);
                }
                let message = serde_json::from_slice(bytes)
                    .context("parse Codex native selection response")?;
                if let Some(selection) = state.response_on(connection, &message)? {
                    if selection.rebind {
                        selected.lock()(selection.method, &selection.thread)?;
                    }
                    control.usage.selected(
                        connection,
                        &selection.thread,
                        message
                            .pointer("/result/modelProvider")
                            .and_then(Value::as_str),
                    );
                }
                Ok(None)
            },
        );
        stopped.store(true, Ordering::Release);
        control.close(connection);
        let upload = upload
            .join()
            .map_err(|_| anyhow::anyhow!("Codex native upload worker panicked"))?;
        download.and(upload)
    })
}

fn inspect_request(
    selections: &Mutex<Selections>,
    connection: u64,
    message: &RequestMetadata<'_>,
    selected: &Mutex<impl FnMut(&str, &str) -> Result<()>>,
    preflight: impl FnOnce() -> Option<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    let admitted_start = {
        let mut state = selections.lock();
        let admitted_start = state.request_on(connection, message)?;
        if let Some(thread) = state.prompt_on(connection, message) {
            selected.lock()("turn/start", &thread)?;
        }
        admitted_start
    };
    let Some(sequence) = admitted_start else {
        return Ok(None);
    };
    // Native config read may block independently of TUI selection traffic.
    // An old request still goes to Codex verbatim if another selection won.
    let Some(rewritten) = preflight() else {
        return Ok(None);
    };
    let state = selections.lock();
    Ok((state.connection == connection
        && state.sequence == sequence
        && state
            .pending
            .values()
            .any(|selection| selection.sequence == sequence))
    .then_some(rewritten))
}

#[derive(serde::Deserialize)]
struct RequestMetadata<'a> {
    id: Option<Value>,
    #[serde(borrow)]
    method: Option<Cow<'a, str>>,
    #[serde(borrow)]
    params: Option<SelectionParams<'a>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectionParams<'a> {
    #[serde(borrow)]
    thread_source: Option<Cow<'a, str>>,
    #[serde(borrow)]
    thread_id: Option<Cow<'a, str>>,
    ephemeral: Option<bool>,
}

#[derive(Default)]
struct Selections {
    sequence: u64,
    tickets: u64,
    connection: u64,
    pending: BTreeMap<(u64, String), Selection>,
    selected_thread: Option<String>,
    bound_thread: Option<String>,
    prompt_observed: bool,
}

struct Selection {
    sequence: u64,
    /// Request order of a resume or fork decided only from Codex's response.
    tentative: Option<u64>,
    method: &'static str,
    expected_thread: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Selected {
    method: &'static str,
    thread: String,
    /// False when Codex reopened the thread the launch is already bound to.
    rebind: bool,
}

impl Selections {
    /// Return the exact admission sequence only for an accepted fresh user start.
    fn request_on(
        &mut self,
        connection: u64,
        message: &RequestMetadata<'_>,
    ) -> Result<Option<u64>> {
        let params = message.params.as_ref();
        let source = params.and_then(|params| params.thread_source.as_deref());
        let ephemeral = params.and_then(|params| params.ephemeral) == Some(true);
        let method = match message.method.as_deref() {
            Some("thread/start") if source == Some("user") => "thread/start",
            Some("thread/fork") if source == Some("user") && !ephemeral => "thread/fork",
            Some("thread/resume") => "thread/resume",
            _ => return Ok(None),
        };
        // An abandoned picker connection cannot reclaim selection authority.
        if connection < self.connection {
            return Ok(None);
        }
        self.connection = connection;
        let id = request_id(message.id.as_ref())
            .context("Codex thread selection has no native request ID")?;
        if self.pending.len() >= MAX_PENDING_SELECTIONS {
            bail!("too many outstanding Codex thread selections");
        }
        let tentative = if method == "thread/start" {
            self.sequence = self
                .sequence
                .checked_add(1)
                .context("Codex selection sequence exhausted")?;
            self.selected_thread = None;
            None
        } else {
            self.tickets = self
                .tickets
                .checked_add(1)
                .context("Codex selection ticket exhausted")?;
            Some(self.tickets)
        };
        let expected_thread = if method == "thread/resume" {
            Some(
                params
                    .and_then(|params| params.thread_id.as_deref())
                    .context("Codex resume has no thread ID")?
                    .to_owned(),
            )
        } else {
            None
        };
        if self
            .pending
            .insert(
                (connection, id),
                Selection {
                    sequence: self.sequence,
                    tentative,
                    method,
                    expected_thread,
                },
            )
            .is_some()
        {
            bail!("Codex reused an outstanding thread selection request ID");
        }
        Ok((method == "thread/start").then_some(self.sequence))
    }

    fn response_on(&mut self, connection: u64, message: &Value) -> Result<Option<Selected>> {
        // JSON-RPC request and response IDs occupy separate namespaces.
        if message.get("method").is_some() {
            return Ok(None);
        }
        let Some(id) = request_id(message.get("id")) else {
            return Ok(None);
        };
        let Some(selection) = self.pending.remove(&(connection, id)) else {
            return Ok(None);
        };
        if connection < self.connection
            || selection.sequence != self.sequence
            || message.get("error").is_some()
        {
            return Ok(None);
        }
        let described = &message["result"]["thread"];
        let thread = described["id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .context("Codex thread selection response has no native thread ID")?;
        if selection
            .expected_thread
            .as_deref()
            .is_some_and(|expected| expected != thread)
        {
            bail!("Codex resumed a different native thread than the TUI requested");
        }
        if let Some(ticket) = selection.tentative {
            if self.bound_thread.is_some() && auxiliary(described) {
                return Ok(None);
            }
            self.sequence = self
                .sequence
                .checked_add(1)
                .context("Codex selection sequence exhausted")?;
            for later in self.pending.values_mut() {
                if later.tentative.is_some_and(|later| later > ticket) {
                    later.sequence = self.sequence;
                }
            }
        }
        self.selected_thread = Some(thread.to_owned());
        let rebind = self.bound_thread.as_deref() != Some(thread);
        self.bound_thread = Some(thread.to_owned());
        Ok(Some(Selected {
            method: selection.method,
            thread: thread.to_owned(),
            rebind,
        }))
    }

    fn prompt_on(&mut self, connection: u64, message: &RequestMetadata<'_>) -> Option<String> {
        if self.prompt_observed
            || connection != self.connection
            || message.method.as_deref() != Some("turn/start")
            || !message
                .id
                .as_ref()
                .is_some_and(|id| id.is_string() || id.is_i64() || id.is_u64())
        {
            return None;
        }
        let thread = message.params.as_ref()?.thread_id.as_deref()?;
        if self.selected_thread.as_deref() != Some(thread) {
            return None;
        }
        // The actual originating TUI request is a submission fact, not native
        // acceptance, model processing or semantic OSC status. No input is kept.
        self.prompt_observed = true;
        Some(thread.to_owned())
    }

    #[cfg(test)]
    fn request(&mut self, message: &Value) -> Result<()> {
        let bytes = serde_json::to_vec(message)?;
        self.request_on(0, &serde_json::from_slice(&bytes)?)?;
        Ok(())
    }

    /// The binding change a response causes, if any.
    #[cfg(test)]
    fn response(&mut self, message: &Value) -> Result<Option<(&'static str, String)>> {
        Ok(self
            .response_on(0, message)?
            .filter(|selected| selected.rebind)
            .map(|selected| (selected.method, selected.thread)))
    }
}

/// Codex's description of a thread the user did not open as their own
/// conversation: a subagent, an attached or temporary side chat, or any thread
/// with a non-user source. A thread without these markers is the user's.
fn auxiliary(thread: &Value) -> bool {
    let named = |key| {
        thread
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    };
    thread.get("ephemeral") == Some(&Value::Bool(true))
        || named("parentThreadId")
        || named("attachedToThreadId")
        || thread
            .get("threadSource")
            .and_then(Value::as_str)
            .is_some_and(|source| source != "user")
        || thread
            .get("source")
            .is_some_and(|source| source.get("subAgent").is_some())
}

fn request_id(id: Option<&Value>) -> Option<String> {
    let id = id?;
    (id.is_string() || id.is_i64() || id.is_u64()).then(|| id.to_string())
}

fn read_exact(
    stream: &mut UnixStream,
    mut bytes: &mut [u8],
    stopped: &AtomicBool,
    allow_eof: bool,
) -> Result<bool> {
    let mut started = false;
    while !bytes.is_empty() {
        if stopped.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(bytes) {
            Ok(0) if stopped.load(Ordering::Acquire) => return Ok(false),
            Ok(0) if !started && allow_eof => return Ok(false),
            Ok(0) => bail!("Codex closed a partial native WebSocket frame"),
            Ok(count) => {
                started = true;
                bytes = &mut bytes[count..];
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) if stopped.load(Ordering::Acquire) => return Ok(false),
            Err(error) => return Err(error).context("read Codex native WebSocket"),
        }
    }
    Ok(true)
}

/// Preserve the HTTP upgrade verbatim, without buffering the first frame into it.
fn upgrade(
    source: &mut UnixStream,
    destination: &mut UnixStream,
    stopped: &AtomicBool,
    response: bool,
) -> Result<bool> {
    let mut header = Vec::with_capacity(512);
    let mut byte = [0];
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() >= 16 * 1024 {
            bail!("Codex native WebSocket HTTP upgrade is too large");
        }
        if !read_exact(source, &mut byte, stopped, header.is_empty())? {
            return Ok(false);
        }
        header.push(byte[0]);
    }
    write_wire(destination, &header, stopped)?;
    if response && !header.starts_with(b"HTTP/1.1 101 ") {
        bail!("Codex app-server rejected the native WebSocket upgrade");
    }
    Ok(true)
}

fn forward(
    source: &mut UnixStream,
    destination: &mut UnixStream,
    stopped: &AtomicBool,
    masked: bool,
    mut inspect: impl FnMut(&[u8], bool) -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    if !upgrade(source, destination, stopped, !masked)? {
        return Ok(());
    }
    let mut fragments = Vec::new();
    let mut fragment_opcode = None;
    let mut message_len = 0_u64;
    let mut payload = Vec::new();
    loop {
        let mut header = [0; 14];
        if !read_exact(source, &mut header[..2], stopped, true)? {
            if fragment_opcode.is_some() && !stopped.load(Ordering::Acquire) {
                bail!("Codex closed an unfinished native WebSocket message");
            }
            return Ok(());
        }
        let final_frame = header[0] & 0x80 != 0;
        let opcode = header[0] & 0x0f;
        if header[0] & 0x70 != 0 || (header[1] & 0x80 != 0) != masked {
            bail!("unsupported Codex native WebSocket frame flags");
        }
        let (length, mut header_len) = match header[1] & 0x7f {
            126 => {
                if !read_exact(source, &mut header[2..4], stopped, false)? {
                    return Ok(());
                }
                (
                    u16::from_be_bytes(header[2..4].try_into().unwrap()) as u64,
                    4,
                )
            }
            127 => {
                if !read_exact(source, &mut header[2..10], stopped, false)? {
                    return Ok(());
                }
                (u64::from_be_bytes(header[2..10].try_into().unwrap()), 10)
            }
            length => (u64::from(length), 2),
        };
        if length > MAX_MESSAGE_BYTES as u64 {
            bail!("Codex native WebSocket frame exceeds its message limit");
        }
        if masked {
            if !read_exact(
                source,
                &mut header[header_len..header_len + 4],
                stopped,
                false,
            )? {
                return Ok(());
            }
            header_len += 4;
        }
        let control_frame = opcode & 8 != 0;
        if control_frame && (!final_frame || length > 125 || !matches!(opcode, 8..=10)) {
            bail!("invalid Codex native WebSocket control frame");
        }
        payload.resize(length as usize, 0);
        if !read_exact(source, &mut payload, stopped, false)? {
            return Ok(());
        }
        if !control_frame {
            message_len += length;
            if message_len > MAX_MESSAGE_BYTES as u64 {
                bail!("Codex native WebSocket message exceeds its limit");
            }
            match opcode {
                1 | 2 if fragment_opcode.is_none() => fragment_opcode = Some(opcode),
                0 if fragment_opcode.is_some() => {}
                _ => bail!("invalid Codex native WebSocket continuation"),
            }
            if fragment_opcode == Some(1) {
                if fragments.len() + payload.len() > MAX_MESSAGE_BYTES {
                    bail!("Codex native WebSocket message exceeds its limit");
                }
                if final_frame && opcode == 1 {
                    if masked {
                        apply_mask(&mut payload, &header[header_len - 4..header_len]);
                    }
                    if let Some(rewritten) = inspect(&payload, true)? {
                        ensure_rewrite_fits(&rewritten)?;
                        payload = rewritten;
                        if masked {
                            header_len =
                                rewrite_masked_length(&mut header, header_len, payload.len());
                        }
                    }
                    if masked {
                        apply_mask(&mut payload, &header[header_len - 4..header_len]);
                    }
                } else {
                    if masked {
                        let mask = &header[header_len - 4..header_len];
                        fragments.extend(
                            payload
                                .iter()
                                .enumerate()
                                .map(|(index, byte)| byte ^ mask[index % 4]),
                        );
                    } else {
                        fragments.extend_from_slice(&payload);
                    }
                    if final_frame {
                        let _ = inspect(&fragments, false)?;
                        fragments.clear();
                    }
                }
            }
            if final_frame {
                fragment_opcode = None;
                message_len = 0;
            }
        }
        // A selected response's final frame cannot reach the TUI before binding.
        write_wire(destination, &header[..header_len], stopped)?;
        write_wire(destination, &payload, stopped)?;
        if opcode == 8 {
            return Ok(());
        }
    }
}

fn ensure_rewrite_fits(payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_MESSAGE_BYTES {
        bail!("rewritten Codex native request exceeds its message limit");
    }
    Ok(())
}

fn rewrite_masked_length(header: &mut [u8; 14], previous: usize, length: usize) -> usize {
    let mask: [u8; 4] = header[previous - 4..previous].try_into().unwrap();
    let offset = match length {
        0..=125 => {
            header[1] = 0x80 | length as u8;
            2
        }
        126..=65535 => {
            header[1] = 0x80 | 126;
            header[2..4].copy_from_slice(&(length as u16).to_be_bytes());
            4
        }
        _ => {
            header[1] = 0x80 | 127;
            header[2..10].copy_from_slice(&(length as u64).to_be_bytes());
            10
        }
    };
    header[offset..offset + 4].copy_from_slice(&mask);
    offset + 4
}

fn write_wire(stream: &mut UnixStream, bytes: &[u8], stopped: &AtomicBool) -> Result<()> {
    match stream.write_all(bytes) {
        Err(_) if stopped.load(Ordering::Acquire) => Ok(()),
        result => result.context("forward Codex native WebSocket bytes"),
    }
}

fn apply_mask(payload: &mut [u8], mask: &[u8]) {
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn passive_usage_observes_native_reads_before_conversation_binding_without_extra_requests()
    -> Result<()> {
        let runtime = tempfile::tempdir()?;
        let native_path = runtime.path().join("native.sock");
        let listener = UnixListener::bind(&native_path)?;
        let (client, mut tui) = UnixStream::pair()?;
        tui.set_read_timeout(Some(Duration::from_secs(2)))?;
        let request = [
            b"GET / HTTP/1.1\r\n\r\n".as_slice(),
            &frame(1, true, br#"{"id":1,"method":"account/read"}"#, true),
            &frame(
                1,
                true,
                br#"{"id":2,"method":"account/rateLimits/read"}"#,
                true,
            ),
        ]
        .concat();
        let response = [
            UPGRADE,
            &frame(1, true, br#"{"id":1,"result":{"account":{"type":"chatgpt","email":"fixture@example.test"}}}"#, false),
            &frame(1, true, br#"{"id":2,"result":{"accountId":"fixture-account","rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":34,"resetsAt":2000},"secondary":{"usedPercent":82,"resetsAt":3000}}}}}"#, false),
        ].concat();
        let reports = Mutex::new(Vec::new());
        codex_usage::observe(
            |report| {
                reports.lock().push(report);
                Ok(())
            },
            |usage| {
                thread::scope(|scope| {
                    let expected_request = &request;
                    let native_response = &response;
                    let server = scope.spawn(move || -> Result<()> {
                        let (mut stream, _) = listener.accept()?;
                        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                        let mut received = vec![0; expected_request.len()];
                        stream.read_exact(&mut received)?;
                        assert_eq!(&received, expected_request);
                        stream.write_all(native_response)?;
                        Ok(())
                    });
                    let application = scope.spawn(|| -> Result<()> {
                        tui.write_all(&request)?;
                        let mut received = vec![0; response.len()];
                        tui.read_exact(&mut received)?;
                        assert_eq!(received, response);
                        Ok(())
                    });
                    let control = Control {
                        usage,
                        stopped: AtomicBool::new(false),
                        streams: Mutex::new(BTreeMap::new()),
                    };
                    let selections = Mutex::new(Selections::default());
                    let selected = Mutex::new(|_: &str, _: &str| -> Result<()> {
                        panic!("no conversation was selected")
                    });
                    tap_connection(
                        client,
                        &native_path,
                        &control,
                        1,
                        &selections,
                        None,
                        &selected,
                    )?;
                    server.join().unwrap()?;
                    application.join().unwrap()?;
                    Ok(())
                })
            },
        )?;
        let reports = reports.lock();
        let report = reports
            .last()
            .context("missing passive usage publication")?;
        assert!(report.active.is_empty());
        assert_eq!(
            report.accounts[0].account.account_id.as_deref(),
            Some("fixture-account")
        );
        let bkpr_protocol::usage::UsageObservation::Available { windows, .. } =
            &report.accounts[0].observation
        else {
            panic!("expected native usage windows")
        };
        assert_eq!(windows[0].used, Some(0.34));
        assert_eq!(windows[0].resets_at_ms, Some(2_000_000));
        assert_eq!(windows[1].used, Some(0.82));
        assert_eq!(windows[1].resets_at_ms, Some(3_000_000));
        Ok(())
    }

    #[test]
    fn only_correlated_user_selection_changes_binding() -> Result<()> {
        let mut state = Selections::default();
        state.request(
            &json!({"id":"select", "method":"thread/start", "params":{"threadSource":"user"}}),
        )?;
        state.request(&json!({"id":"title", "method":"thread/start", "params":{"threadSource":"thread_title", "ephemeral":true}}))?;
        assert!(
            state
                .response(
                    &json!({"method":"thread/started", "params":{"thread":{"id":"foreign"}}})
                )?
                .is_none()
        );
        assert!(
            state
                .response(&json!({"id":"title", "result":{"thread":{"id":"title-thread"}}}))?
                .is_none()
        );
        assert_eq!(
            state.response(&json!({"id":"select", "result":{"thread":{"id":"selected"}}}))?,
            Some(("thread/start", "selected".to_owned()))
        );
        assert!(
            state
                .response(&json!({"id":"select", "result":{"thread":{"id":"replayed"}}}))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn prompt_submission_requires_the_current_tui_connection_and_selected_thread() -> Result<()> {
        let mut state = Selections::default();
        let prompt: RequestMetadata<'_> = serde_json::from_slice(
            br#"{"id":"prompt","method":"turn/start","params":{"threadId":"root","input":[{"type":"text","text":"PRIVATE_PROMPT"}]}}"#,
        )?;
        assert!(state.prompt_on(0, &prompt).is_none());
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"root"}}))?;
        state.response(&json!({"id":1,"result":{"thread":{"id":"root"}}}))?;
        assert!(state.prompt_on(1, &prompt).is_none());
        let foreign: RequestMetadata<'_> = serde_json::from_slice(
            br#"{"id":"foreign","method":"turn/start","params":{"threadId":"another-thread"}}"#,
        )?;
        assert!(state.prompt_on(0, &foreign).is_none());
        let notification: RequestMetadata<'_> =
            serde_json::from_slice(br#"{"method":"turn/started","params":{"threadId":"root"}}"#)?;
        assert!(state.prompt_on(0, &notification).is_none());
        assert_eq!(state.prompt_on(0, &prompt).as_deref(), Some("root"));
        assert!(state.prompt_on(0, &prompt).is_none());
        state.request(&json!({"id":2,"method":"thread/resume","params":{"threadId":"root"}}))?;
        state.response(&json!({"id":2,"result":{"thread":{"id":"root"}}}))?;
        assert!(state.prompt_on(0, &prompt).is_none(), "one fact per launch");
        Ok(())
    }

    #[test]
    fn temporary_fork_keeps_the_main_thread_selected_for_prompt_capture() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"main"}}))?;
        state.response(&json!({"id":1,"result":{"thread":{"id":"main"}}}))?;
        state.request(&json!({
            "id":2, "method":"thread/fork",
            "params":{"threadSource":"user","threadId":"main","ephemeral":true}
        }))?;
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"side"}}}))?,
            None
        );
        let side = serde_json::from_slice(
            br#"{"id":3,"method":"turn/start","params":{"threadId":"side"}}"#,
        )?;
        let main = serde_json::from_slice(
            br#"{"id":4,"method":"turn/start","params":{"threadId":"main"}}"#,
        )?;
        assert!(state.prompt_on(0, &side).is_none());
        assert_eq!(state.prompt_on(0, &main).as_deref(), Some("main"));
        Ok(())
    }

    #[test]
    fn temporary_fork_does_not_supersede_a_pending_ordinary_fork() -> Result<()> {
        let mut state = Selections::default();
        for (id, ephemeral) in [(1, false), (2, true)] {
            state.request(&json!({
                "id":id, "method":"thread/fork",
                "params":{"threadSource":"user","threadId":"main","ephemeral":ephemeral}
            }))?;
        }
        assert_eq!(
            state.response(&json!({"id":1,"result":{"thread":{"id":"fork"}}}))?,
            Some(("thread/fork", "fork".to_owned()))
        );
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"side"}}}))?,
            None
        );
        Ok(())
    }

    #[test]
    fn pending_new_selection_cannot_attribute_an_old_thread_prompt() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"old"}}))?;
        state.response(&json!({"id":1,"result":{"thread":{"id":"old"}}}))?;
        state.request(&json!({"id":2,"method":"thread/start","params":{"threadSource":"user"}}))?;
        let prompt: RequestMetadata<'_> = serde_json::from_slice(
            br#"{"id":"prompt","method":"turn/start","params":{"threadId":"old"}}"#,
        )?;
        assert!(state.prompt_on(0, &prompt).is_none());
        state.response(&json!({"id":2,"result":{"thread":{"id":"new"}}}))?;
        assert!(state.prompt_on(0, &prompt).is_none());
        Ok(())
    }

    #[test]
    fn rebinds_on_selection_after_first() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/start","params":{"threadSource":"user"}}))?;
        assert_eq!(
            state.response(&json!({"id":1,"result":{"thread":{"id":"first"}}}))?,
            Some(("thread/start", "first".to_owned()))
        );
        // No selection is pending now, so model output is not parsed.
        assert!(state.pending.is_empty());
        state.request(&json!({"id":2,"method":"thread/resume","params":{"threadId":"resumed"}}))?;
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"resumed"}}}))?,
            Some(("thread/resume", "resumed".to_owned()))
        );
        state.request(&json!({"id":3,"method":"thread/start","params":{"threadSource":"user"}}))?;
        assert_eq!(
            state.response(&json!({"id":3,"result":{"thread":{"id":"fresh"}}}))?,
            Some(("thread/start", "fresh".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn stale_selection_cannot_overwrite_newer_selection() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"old"}}))?;
        state.request(&json!({"id":2,"method":"thread/fork","params":{"threadSource":"user","threadId":"parent"}}))?;
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"fork"}}}))?,
            Some(("thread/fork", "fork".to_owned()))
        );
        assert!(
            state
                .response(&json!({"id":1,"result":{"thread":{"id":"old"}}}))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn failed_selection_and_mismatched_resume_never_bind() -> Result<()> {
        let mut state = Selections::default();
        state
            .request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"requested"}}))?;
        assert!(
            state
                .response(&json!({"id":1,"error":{"message":"not found"}}))?
                .is_none()
        );
        state
            .request(&json!({"id":2,"method":"thread/resume","params":{"threadId":"requested"}}))?;
        assert!(
            state
                .response(&json!({"id":2,"result":{"thread":{"id":"wrong"}}}))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn request_ids_keep_string_and_integer_namespaces_separate() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":7,"method":"thread/resume","params":{"threadId":"numeric"}}))?;
        assert!(
            state
                .response(&json!({"id":"7","result":{"thread":{"id":"wrong"}}}))?
                .is_none()
        );
        assert!(
            state
                .response(&json!({"id":7,"method":"server/request"}))?
                .is_none()
        );
        assert_eq!(
            state.response(&json!({"id":7,"result":{"thread":{"id":"numeric"}}}))?,
            Some(("thread/resume", "numeric".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn reconnect_request_ids_do_not_alias_and_old_connection_cannot_rebind() -> Result<()> {
        let mut state = Selections::default();
        let old = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"old"}}"#,
        )?;
        let new = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"new"}}"#,
        )?;
        state.request_on(1, &old)?;
        state.request_on(2, &new)?;
        assert!(
            state
                .response_on(1, &json!({"id":1,"result":{"thread":{"id":"old"}}}))?
                .is_none()
        );
        assert_eq!(
            state.response_on(2, &json!({"id":1,"result":{"thread":{"id":"new"}}}))?,
            Some(Selected {
                method: "thread/resume",
                thread: "new".into(),
                rebind: true
            })
        );
        Ok(())
    }

    fn subagent(id: &str) -> Value {
        json!({"thread":{
            "id":id, "ephemeral":false, "threadSource":"subagent", "parentThreadId":"main",
            "source":{"subAgent":{"thread_spawn":{"parent_thread_id":"main","depth":1}}}
        }})
    }

    fn bound_to_main() -> Result<Selections> {
        let mut state = Selections::default();
        state.request(&json!({"id":0,"method":"thread/start","params":{"threadSource":"user"}}))?;
        state.response(&json!({"id":0,"result":{"thread":{"id":"main"}}}))?;
        Ok(state)
    }

    #[test]
    fn auxiliary_threads_never_replace_the_bound_thread() -> Result<()> {
        let mut state = bound_to_main()?;
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"agent"}}))?;
        assert_eq!(
            state.response(&json!({"id":1,"result":subagent("agent")}))?,
            None
        );
        for (id, thread) in [
            (
                2,
                json!({"id":"saved-side","attachedToThreadId":"main","threadSource":"user"}),
            ),
            (
                3,
                json!({"id":"temporary","ephemeral":true,"threadSource":"user"}),
            ),
            (4, json!({"id":"review","threadSource":"review"})),
        ] {
            let target = thread["id"].clone();
            state
                .request(&json!({"id":id,"method":"thread/resume","params":{"threadId":target}}))?;
            assert_eq!(
                state.response(&json!({"id":id,"result":{"thread":thread}}))?,
                None
            );
        }
        let main = serde_json::from_slice(
            br#"{"id":9,"method":"turn/start","params":{"threadId":"main"}}"#,
        )?;
        assert_eq!(state.prompt_on(0, &main).as_deref(), Some("main"));
        Ok(())
    }

    #[test]
    fn user_threads_without_markers_still_switch() -> Result<()> {
        let mut state = bound_to_main()?;
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"older"}}))?;
        assert_eq!(
            state.response(&json!({"id":1,"result":{"thread":{
                "id":"older","ephemeral":false,"threadSource":"user","parentThreadId":null,
                "attachedToThreadId":null,"source":"cli"
            }}}))?,
            Some(("thread/resume", "older".to_owned()))
        );
        state.request(&json!({"id":2,"method":"thread/resume","params":{"threadId":"legacy"}}))?;
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"legacy"}}}))?,
            Some(("thread/resume", "legacy".to_owned()))
        );
        state.request(
            &json!({"id":3,"method":"thread/fork","params":{"threadSource":"user","threadId":"legacy"}}),
        )?;
        assert_eq!(
            state.response(&json!({"id":3,"result":{"thread":{
                "id":"fork","forkedFromId":"legacy","threadSource":"user","ephemeral":false
            }}}))?,
            Some(("thread/fork", "fork".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn the_first_selection_is_accepted_whatever_codex_says() -> Result<()> {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"agent"}}))?;
        assert_eq!(
            state.response(&json!({"id":1,"result":subagent("agent")}))?,
            Some(("thread/resume", "agent".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn a_pending_resume_leaves_the_bound_thread_eligible() -> Result<()> {
        let mut state = bound_to_main()?;
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"agent"}}))?;
        let main = serde_json::from_slice(
            br#"{"id":2,"method":"turn/start","params":{"threadId":"main"}}"#,
        )?;
        assert_eq!(state.prompt_on(0, &main).as_deref(), Some("main"));
        Ok(())
    }

    #[test]
    fn overlapping_selections_end_on_the_last_deliberate_request() -> Result<()> {
        for responses in [[1, 2, 3], [3, 2, 1], [2, 3, 1], [2, 1, 3]] {
            let mut state = bound_to_main()?;
            let mut last = None;
            state
                .request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"first"}}))?;
            state
                .request(&json!({"id":2,"method":"thread/resume","params":{"threadId":"agent"}}))?;
            state.request(
                &json!({"id":3,"method":"thread/resume","params":{"threadId":"second"}}),
            )?;
            for id in responses {
                let result = match id {
                    1 => json!({"thread":{"id":"first","threadSource":"user"}}),
                    2 => subagent("agent"),
                    _ => json!({"thread":{"id":"second","threadSource":"user"}}),
                };
                if let Some((_, thread)) = state.response(&json!({"id":id,"result":result}))? {
                    last = Some(thread);
                }
            }
            assert_eq!(last.as_deref(), Some("second"), "responses {responses:?}");
            assert_eq!(state.selected_thread.as_deref(), Some("second"));
        }
        Ok(())
    }

    #[test]
    fn a_later_start_supersedes_a_pending_resume() -> Result<()> {
        let mut state = bound_to_main()?;
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"older"}}))?;
        state.request(&json!({"id":2,"method":"thread/start","params":{"threadSource":"user"}}))?;
        assert_eq!(
            state.response(&json!({"id":2,"result":{"thread":{"id":"fresh"}}}))?,
            Some(("thread/start", "fresh".to_owned()))
        );
        assert_eq!(
            state.response(&json!({"id":1,"result":{"thread":{"id":"older"}}}))?,
            None
        );
        Ok(())
    }

    #[test]
    fn reopening_the_bound_thread_keeps_its_binding() -> Result<()> {
        let mut state = bound_to_main()?;
        let resume = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"main"}}"#,
        )?;
        state.request_on(1, &resume)?;
        assert_eq!(
            state.response_on(
                1,
                &json!({"id":1,"result":{"thread":{"id":"main","threadSource":"user"}}})
            )?,
            Some(Selected {
                method: "thread/resume",
                thread: "main".into(),
                rebind: false
            })
        );
        Ok(())
    }

    const UPGRADE: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";

    fn frame(opcode: u8, final_frame: bool, bytes: &[u8], masked: bool) -> Vec<u8> {
        let mut frame = vec![opcode | if final_frame { 0x80 } else { 0 }];
        let mask_flag = if masked { 0x80 } else { 0 };
        if bytes.len() < 126 {
            frame.push(mask_flag | bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(mask_flag | 126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(mask_flag | 127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        let mask = [13, 7, 19, 3];
        if masked {
            frame.extend_from_slice(&mask);
        }
        let offset = frame.len();
        frame.extend_from_slice(bytes);
        if masked {
            apply_mask(&mut frame[offset..], &mask);
        }
        frame
    }

    #[test]
    fn fragmented_native_response_binds_before_final_bytes_and_preserves_control_frames()
    -> Result<()> {
        for masked in [false, true] {
            let message =
                serde_json::to_vec(&json!({"id":"selection","result":{"thread":{"id":"native"}}}))?;
            let first = frame(1, false, &message[..17], masked);
            let ping = frame(9, true, b"native-ping", masked);
            let last = frame(0, true, &message[17..], masked);
            let prefix = [UPGRADE, &first, &ping].concat();
            let wire = [&prefix[..], &last].concat();
            let (mut producer, mut source) = UnixStream::pair()?;
            let (mut destination, mut consumer) = UnixStream::pair()?;
            consumer.set_read_timeout(Some(Duration::from_secs(2)))?;
            producer.write_all(&wire)?;
            producer.shutdown(Shutdown::Write)?;
            let mut observed = 0;
            forward(
                &mut source,
                &mut destination,
                &AtomicBool::new(false),
                masked,
                |bytes, unfragmented| {
                    assert!(!unfragmented);
                    assert_eq!(bytes, message);
                    let mut before_binding = vec![0; prefix.len()];
                    consumer.read_exact(&mut before_binding)?;
                    assert_eq!(before_binding, prefix);
                    consumer.set_nonblocking(true)?;
                    assert_eq!(
                        consumer.read(&mut [0]).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    consumer.set_nonblocking(false)?;
                    observed += 1;
                    Ok(None)
                },
            )?;
            destination.shutdown(Shutdown::Write)?;
            let mut after_binding = Vec::new();
            consumer.read_to_end(&mut after_binding)?;
            assert_eq!(after_binding, last);
            assert_eq!(observed, 1);
        }
        Ok(())
    }

    #[test]
    fn unfragmented_extended_frame_keeps_exact_wire_bytes() -> Result<()> {
        let message = serde_json::to_vec(
            &json!({"id":1,"method":"thread/start","params":{"threadSource":"user","config":{"instruction": "x".repeat(256)}}}),
        )?;
        let wire = [UPGRADE, &frame(1, true, &message, true)].concat();
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, mut consumer) = UnixStream::pair()?;
        producer.write_all(&wire)?;
        producer.shutdown(Shutdown::Write)?;
        let mut observed = 0;
        forward(
            &mut source,
            &mut destination,
            &AtomicBool::new(false),
            true,
            |bytes, unfragmented| {
                assert!(unfragmented);
                assert_eq!(bytes, message);
                observed += 1;
                Ok(None)
            },
        )?;
        destination.shutdown(Shutdown::Write)?;
        let mut received = Vec::new();
        consumer.read_to_end(&mut received)?;
        assert_eq!(received, wire);
        assert_eq!(observed, 1);
        Ok(())
    }

    #[test]
    fn rewritten_native_start_preserves_mask_and_reencodes_payload_length() -> Result<()> {
        let original = b"{\"id\":7,\"method\":\"thread/start\",\"params\":{}}";
        let patched = serde_json::to_vec(&json!({"id":7,"method":"thread/start",
            "params":{"config":{"mcp_servers.bkpr.tools.channel_post.approval_mode":"approve",
                "native_setting":"x".repeat(256)}}}))?;
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, mut consumer) = UnixStream::pair()?;
        producer.write_all(&[UPGRADE, &frame(1, true, original, true)].concat())?;
        producer.shutdown(Shutdown::Write)?;
        forward(
            &mut source,
            &mut destination,
            &AtomicBool::new(false),
            true,
            |bytes, whole| {
                assert!(whole);
                assert_eq!(bytes, original);
                Ok(Some(patched.clone()))
            },
        )?;
        destination.shutdown(Shutdown::Write)?;
        let mut received = Vec::new();
        consumer.read_to_end(&mut received)?;
        assert_eq!(
            received,
            [UPGRADE, &frame(1, true, &patched, true)].concat()
        );
        Ok(())
    }

    #[test]
    fn native_turn_request_is_forwarded_unchanged_and_observed_without_prompt_content() -> Result<()>
    {
        let mut state = Selections::default();
        state.request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"root"}}))?;
        state.response(&json!({"id":1,"result":{"thread":{"id":"root"}}}))?;
        let message = serde_json::to_vec(&json!({
            "id":2, "method":"turn/start",
            "params":{"threadId":"root","input":[{"type":"text","text":"PRIVATE_PROMPT"}]},
        }))?;
        let wire = [UPGRADE, &frame(1, true, &message, true)].concat();
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, mut consumer) = UnixStream::pair()?;
        producer.write_all(&wire)?;
        producer.shutdown(Shutdown::Write)?;
        let mut observed = Vec::new();
        forward(
            &mut source,
            &mut destination,
            &AtomicBool::new(false),
            true,
            |bytes, _| {
                let request: RequestMetadata<'_> = serde_json::from_slice(bytes)?;
                state.request_on(0, &request)?;
                if let Some(thread) = state.prompt_on(0, &request) {
                    observed.push(("turn/start", thread));
                }
                Ok(None)
            },
        )?;
        destination.shutdown(Shutdown::Write)?;
        let mut forwarded = Vec::new();
        consumer.read_to_end(&mut forwarded)?;
        assert_eq!(forwarded, wire);
        assert_eq!(observed, vec![("turn/start", "root".to_owned())]);
        assert!(!serde_json::to_string(&observed)?.contains("PRIVATE_PROMPT"));
        Ok(())
    }

    #[test]
    fn truncated_and_oversized_native_frames_fail_closed() -> Result<()> {
        for bytes in [
            vec![0x81],
            vec![0x81, 126],
            vec![0x81, 127, 0],
            vec![0x81, 0x80],
            vec![0x01, 0],
            vec![0x81, 3, b'{'],
            vec![0x89, 126, 0, 126],
            vec![0x01, 0, 0x81, 0],
            [
                vec![0x81, 127],
                (MAX_MESSAGE_BYTES as u64 + 1).to_be_bytes().to_vec(),
            ]
            .concat(),
        ] {
            let masked = bytes.get(1).is_some_and(|byte| byte & 0x80 != 0);
            let (mut producer, mut source) = UnixStream::pair()?;
            let (mut destination, _consumer) = UnixStream::pair()?;
            producer.write_all(UPGRADE)?;
            producer.write_all(&bytes)?;
            producer.shutdown(Shutdown::Write)?;
            assert!(
                forward(
                    &mut source,
                    &mut destination,
                    &AtomicBool::new(false),
                    masked,
                    |_, _| Ok(None)
                )
                .is_err(),
                "{bytes:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn controlled_shutdown_can_interrupt_partial_native_frame() -> Result<()> {
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, _consumer) = UnixStream::pair()?;
        codex_usage::observe(
            |_| Ok(()),
            |usage| {
                let control = Control {
                    usage,
                    stopped: AtomicBool::new(false),
                    streams: Mutex::new(BTreeMap::new()),
                };
                producer.write_all(UPGRADE)?;
                producer.write_all(&[0x81, 127])?;
                source.set_read_timeout(Some(IO_INTERVAL))?;
                thread::scope(|scope| {
                    scope.spawn(|| {
                        thread::sleep(Duration::from_millis(25));
                        control.stop();
                    });
                    forward(
                        &mut source,
                        &mut destination,
                        &control.stopped,
                        false,
                        |_, _| Ok(None),
                    )
                })?;
                Ok(())
            },
        )?;
        Ok(())
    }

    #[test]
    fn approval_preflight_requires_the_admitted_user_start_and_rechecks_its_epoch() -> Result<()> {
        let selections = Mutex::new(Selections::default());
        let selected =
            Mutex::new(|_: &str, _: &str| -> Result<()> { panic!("no prompts in fixture") });
        let start: RequestMetadata<'_> = serde_json::from_slice(
            br#"{"id":1,"method":"thread/start","params":{"threadSource":"user"}}"#,
        )?;
        let resume: RequestMetadata<'_> = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"new"}}"#,
        )?;
        assert_eq!(
            inspect_request(&selections, 2, &start, &selected, || Some(vec![1]))?,
            Some(vec![1])
        );
        assert!(inspect_request(&selections, 1, &start, &selected, || unreachable!())?.is_none());
        for request in [
            br#"{"id":2,"method":"thread/start","params":{}}"#.as_slice(),
            br#"{"id":2,"method":"thread/start","params":{"threadSource":null}}"#,
            br#"{"id":2,"method":"thread/start","params":{"threadSource":"thread_title"}}"#,
        ] {
            let message = serde_json::from_slice(request)?;
            assert!(
                inspect_request(&selections, 3, &message, &selected, || unreachable!())?.is_none()
            );
        }
        let superseded = inspect_request(&selections, 3, &start, &selected, || {
            let mut state = selections
                .try_lock()
                .expect("preflight must not hold the selection lock");
            state.request_on(4, &resume).unwrap();
            Some(vec![2])
        })?;
        assert!(superseded.is_none());
        assert!(
            selections
                .lock()
                .response_on(3, &json!({"id":1,"result":{"thread":{"id":"old"}}}))?
                .is_none()
        );
        assert_eq!(
            selections
                .lock()
                .response_on(4, &json!({"id":1,"result":{"thread":{"id":"new"}}}))?,
            Some(Selected {
                method: "thread/resume",
                thread: "new".into(),
                rebind: true
            })
        );
        Ok(())
    }

    #[test]
    fn abandoned_picker_cannot_issue_a_newer_selection() -> Result<()> {
        let mut state = Selections::default();
        let old = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"old"}}"#,
        )?;
        let current = serde_json::from_slice(
            br#"{"id":1,"method":"thread/resume","params":{"threadId":"current"}}"#,
        )?;
        state.request_on(2, &current)?;
        state.request_on(1, &old)?;
        assert!(
            state
                .response_on(1, &json!({"id":1,"result":{"thread":{"id":"old"}}}))?
                .is_none()
        );
        assert_eq!(
            state.response_on(2, &json!({"id":1,"result":{"thread":{"id":"current"}}}))?,
            Some(Selected {
                method: "thread/resume",
                thread: "current".into(),
                rebind: true
            })
        );
        Ok(())
    }

    #[test]
    fn rejected_upgrade_is_forwarded_but_not_parsed_as_frames() -> Result<()> {
        let wire = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, mut consumer) = UnixStream::pair()?;
        producer.write_all(wire)?;
        assert!(
            forward(
                &mut source,
                &mut destination,
                &AtomicBool::new(false),
                false,
                |_, _| panic!("HTTP is not JSON")
            )
            .is_err()
        );
        let mut forwarded = vec![0; wire.len()];
        consumer.read_exact(&mut forwarded)?;
        assert_eq!(forwarded, wire);
        Ok(())
    }

    #[test]
    fn binding_failure_withholds_selected_final_frame() -> Result<()> {
        let wire = [
            UPGRADE,
            &frame(
                1,
                true,
                br#"{"id":1,"result":{"thread":{"id":"native"}}}"#,
                false,
            ),
        ]
        .concat();
        let (mut producer, mut source) = UnixStream::pair()?;
        let (mut destination, mut consumer) = UnixStream::pair()?;
        producer.write_all(&wire)?;
        assert!(
            forward(
                &mut source,
                &mut destination,
                &AtomicBool::new(false),
                false,
                |_, _| bail!("capture authorization revoked")
            )
            .is_err()
        );
        destination.shutdown(Shutdown::Write)?;
        let mut forwarded = Vec::new();
        consumer.read_to_end(&mut forwarded)?;
        assert_eq!(forwarded, UPGRADE);
        Ok(())
    }

    #[test]
    #[ignore = "subprocess supervisor fixture"]
    fn supervisor_child_fixture() {
        if std::env::var_os("BKPR_CODEX_SUPERVISOR_TEST_CHILD").as_deref()
            == Some(std::ffi::OsStr::new("tui"))
        {
            loop {
                thread::park();
            }
        }
    }

    #[test]
    fn native_exit_or_cancellation_reaps_foreground_tui() -> Result<()> {
        use std::process::{Command, Stdio};
        let executable = std::env::current_exe()?;
        let module = module_path!().split_once("::").unwrap().1;
        let fixture = format!("{module}::supervisor_child_fixture");
        let command = |role: &str| {
            let mut command = Command::new(&executable);
            command
                .args(["--exact", &fixture, "--ignored", "--nocapture"])
                .env("BKPR_CODEX_SUPERVISOR_TEST_CHILD", role)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        for cancelled in [false, true] {
            let runtime = tempfile::tempdir()?;
            let listener = UnixListener::bind(runtime.path().join("tui.sock"))?;
            let mut native = ProcessGroup::spawn(&mut command("native"))?;
            assert!(native.wait()?.success());
            let tui = command("tui").spawn()?;
            let pid = tui.id();
            let cancellation = AtomicUsize::new(if cancelled { libc::SIGHUP as usize } else { 0 });
            assert!(
                codex_usage::observe(
                    |_| Ok(()),
                    |usage| supervise(
                        tui,
                        listener,
                        &runtime.path().join("unused.sock"),
                        &mut native,
                        &cancellation,
                        None,
                        Callbacks {
                            usage,
                            selected: |_: &str, _: &str| panic!("no selection")
                        },
                    )
                )
                .is_err()
            );
            // waitpid reports ECHILD only after the supervisor has reaped its child.
            let wait = rustix::process::waitpid(
                rustix::process::Pid::from_raw(pid as i32),
                rustix::process::WaitOptions::NOHANG,
            );
            assert_eq!(
                wait.map(|exit| exit.is_some()),
                Err(rustix::io::Errno::CHILD)
            );
        }
        Ok(())
    }

    #[test]
    fn exited_app_server_reports_its_status_and_retires_its_helpers() -> Result<()> {
        use std::os::fd::OwnedFd;
        use std::process::{Command, Stdio};
        let runtime = tempfile::tempdir()?;
        let listener = UnixListener::bind(runtime.path().join("tui.sock"))?;
        let (mut held, helper) = UnixStream::pair()?;
        held.set_read_timeout(Some(Duration::from_secs(2)))?;
        // The helper keeps the leader's group and stdout after the leader exits.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & exit 7"])
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(helper))
            .stderr(Stdio::null());
        let mut native = ProcessGroup::spawn(&mut command)?;
        drop(command);
        let tui = Command::new("/bin/sh")
            .args(["-c", "exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let error = codex_usage::observe(
            |_| Ok(()),
            |usage| {
                supervise(
                    tui,
                    listener,
                    &runtime.path().join("unused.sock"),
                    &mut native,
                    &AtomicUsize::new(0),
                    None,
                    Callbacks {
                        usage,
                        selected: |_: &str, _: &str| panic!("no selection"),
                    },
                )
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("exit status: 7"), "{error:#}");
        assert_eq!(
            held.read(&mut [0; 1])
                .context("app-server helper outlived its reaped leader")?,
            0
        );
        Ok(())
    }

    #[test]
    fn large_native_frames_keep_exact_bytes_and_distinguish_optional_usage_admission() -> Result<()>
    {
        use bkpr_protocol::usage::UsageObservation;
        let quota = json!({"id":7,"result":{"accountId":"fixture-account","rateLimits":{
            "limitId":"codex","primary":{"usedPercent":42}
        }}});
        for mode in [
            "unrelated",
            "oversized-quota",
            "large-settings",
            "reordered-small-quota",
        ] {
            let large = "x".repeat(1024 * 1024);
            let payloads = match mode {
                "unrelated" => vec![
                    serde_json::to_vec(&json!({"method":"thread/history/updated","params":{"history":large}}))?,
                    serde_json::to_vec(&quota)?,
                ],
                "oversized-quota" => vec![serde_json::to_vec(&quota)?, serde_json::to_vec(&json!({
                    "id":8,"result":{"accountId":"fixture-account","rateLimits":{
                        "limitId":"codex","primary":{"usedPercent":99},"unused":large
                    }}
                }))?],
                "large-settings" => vec![
                    serde_json::to_vec(&quota)?,
                    serde_json::to_vec(&json!({"emittedAtMs":12345,"method":"thread/settings/updated","params":{
                        "threadId":"native-thread","threadSettings":{
                            "collaborationMode":{"mode":"default","settings":{"model":"native-model","developer_instructions":large}},
                            "modelProvider":"openai"
                        }
                    }}))?,
                ],
                "reordered-small-quota" => vec![br#"{"result":{"accountId":"fixture-account","rateLimits":{"limitId":"codex","primary":{"usedPercent":42}}},"id":7}"#.to_vec()],
                _ => unreachable!(),
            };
            let mut wire = UPGRADE.to_vec();
            for payload in payloads {
                wire.extend(frame(1, true, &payload, false));
            }
            let reports = Mutex::new(Vec::new());
            codex_usage::observe(
                |report| {
                    reports.lock().push(report);
                    Ok(())
                },
                |usage| {
                    usage.connected(1);
                    usage.selected(
                        1,
                        "native-thread",
                        Some(if mode == "large-settings" {
                            "custom"
                        } else {
                            "openai"
                        }),
                    );
                    usage.request(1, Some("account/rateLimits/read"), Some(&json!(7)), None);
                    usage.request(1, Some("account/rateLimits/read"), Some(&json!(8)), None);
                    let (mut producer, mut source) = UnixStream::pair()?;
                    let (mut destination, mut consumer) = UnixStream::pair()?;
                    for stream in [&producer, &source, &destination, &consumer] {
                        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                    }
                    thread::scope(|scope| {
                        let send = scope.spawn(|| -> Result<()> {
                            producer.write_all(&wire)?;
                            producer.shutdown(Shutdown::Write)?;
                            Ok(())
                        });
                        let receive = scope.spawn(|| -> Result<()> {
                            let mut received = vec![0; wire.len()];
                            consumer.read_exact(&mut received)?;
                            assert_eq!(
                                received, wire,
                                "{mode}: optional capture cannot change relay bytes"
                            );
                            Ok(())
                        });
                        forward(
                            &mut source,
                            &mut destination,
                            &AtomicBool::new(false),
                            false,
                            |bytes, _| {
                                usage.response(1, bytes);
                                Ok(None)
                            },
                        )?;
                        send.join().unwrap()?;
                        receive.join().unwrap()?;
                        Ok::<_, anyhow::Error>(())
                    })
                },
            )?;
            let reports = reports.lock();
            let last = reports.last().context("usage publication")?;
            if mode == "oversized-quota" {
                assert!(last.accounts.iter().all(|account| matches!(
                    account.observation,
                    UsageObservation::Unavailable { .. }
                )));
            } else {
                let account = last
                    .accounts
                    .iter()
                    .find(|account| {
                        account.account.account_id.as_deref() == Some("fixture-account")
                    })
                    .context("retained native account")?;
                let UsageObservation::Available { windows, .. } = &account.observation else {
                    panic!("{mode}: expected allowances")
                };
                assert_eq!(windows[0].used, Some(0.42), "{mode}");
                assert!(windows[0].observed_at_ms.is_some_and(|at| at > 0));
                assert_eq!(
                    last.active[0].account_id.as_deref(),
                    Some("fixture-account"),
                    "{mode}: native provider selection"
                );
            }
        }
        Ok(())
    }
}
