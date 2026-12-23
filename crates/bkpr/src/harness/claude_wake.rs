//! Launch-owned receiver behind Claude's native wake mod.
//!
//! The mod starts one helper process and submits its body-free pointers to
//! Claude's prompt queue. This side owns the daemon receiver, follows the bound
//! conversation and records what Claude answered. Nothing here offers a wake twice.
use super::{Capture, agent, claude_inbox};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::AgentWakeOutcome;
use notify::{RecursiveMode, Watcher};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, TryLockError},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, sync_channel},
    },
    time::{Duration, Instant},
};

/// First Claude release whose mods can hold a two-way helper process.
const FIRST_SUPPORTED: (u64, u64, u64) = (2, 1, 336);
const MOD_START: Duration = Duration::from_secs(10);
const REBIND: Duration = Duration::from_secs(3);
const MAX_LINE: u64 = 8192;
const MAX_REASON: usize = 400;

/// The newest helper of this launch. That helper keeps the file locked while it
/// runs, so the lock, not the file, proves the mod is serving.
const OWNER: &str = "wake-owner";
/// How long one wait for an ownership change lasts before it starts over.
const OWNER_WAIT: Duration = Duration::from_secs(3600);
/// Orders receiver registrations of this launch's helpers.
const REGISTRATION: &str = "wake-registration";
/// The conversation most recently bound by Claude's own hook.
const SESSION: &str = "wake-session";

fn read(directory: &Path, name: &str) -> Result<Option<String>> {
    match fs::read_to_string(directory.join(name)) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read Claude wake state"),
    }
}

/// Replace a launch-private value atomically, so readers need no lock.
fn publish(directory: &Path, name: &str, value: &str) -> Result<()> {
    replace(directory, name, value, false).map(drop)
}

fn replace(directory: &Path, name: &str, value: &str, locked: bool) -> Result<File> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(value.as_bytes())?;
    if locked {
        file.as_file().try_lock()?;
    }
    file.persist(directory.join(name))
        .context("publish Claude wake state")
}

/// Hold the launch's registration turn. Ownership only changes in such a turn, so
/// a helper that checks it here can't register after its successor.
fn registration_turn(directory: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(directory.join(REGISTRATION))?;
    file.lock()?;
    Ok(file)
}

/// Make `owner` this launch's only helper until another one takes over.
fn take_ownership(directory: &Path, owner: &str) -> Result<File> {
    let _turn = registration_turn(directory)?;
    replace(directory, OWNER, owner, true)
}

/// Whether a helper is running for this launch now.
fn serving(directory: &Path) -> Result<bool> {
    let file = match File::open(directory.join(OWNER)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("open Claude wake owner"),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error).context("check Claude wake owner"),
    }
}

/// Record the conversation the daemon has just bound for this launch.
pub(super) fn conversation_bound(directory: &Path, session: &str) -> Result<()> {
    if read(directory, SESSION)?.as_deref() != Some(session) {
        publish(directory, SESSION, session)?;
    }
    Ok(())
}

struct Changes {
    receiver: Receiver<()>,
    failure: Arc<Mutex<Option<notify::Error>>>,
    _watcher: notify::RecommendedWatcher,
}

impl Changes {
    fn watch(directory: &Path) -> Result<Self> {
        let (sender, receiver) = sync_channel(1);
        let failure = Arc::new(Mutex::new(None));
        let retained = Arc::clone(&failure);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                match event {
                    Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
                    Ok(_) => {}
                    Err(error) => *retained.lock().expect("watcher error lock") = Some(error),
                }
                let _ = sender.try_send(());
            })?;
        watcher.watch(directory, RecursiveMode::NonRecursive)?;
        Ok(Self {
            receiver,
            failure,
            _watcher: watcher,
        })
    }

    /// Wait until `ready` yields a value, or return `None` at the deadline.
    fn wait<T>(
        &self,
        timeout: Duration,
        mut ready: impl FnMut() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = ready()? {
                return Ok(Some(value));
            }
            match self
                .receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => bail!("Claude wake watcher disconnected"),
            }
            if let Some(error) = self.failure.lock().expect("watcher error lock").take() {
                return Err(error.into());
            }
        }
    }
}

/// How this Claude process receives wakes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// This Claude predates the mod API, so its hooks remain the native path.
    Hooks,
    /// The wake mod's helper is running in this launch.
    Mod,
    /// This Claude supports the mod but isn't running it.
    Unavailable,
}

/// Whether the agent string Claude gives its children names a supported release.
/// Releases without that string are older; a foreign one stays undecided and is
/// treated as supported, so it can never select another transport by accident.
fn supported(agent: Option<&str>) -> bool {
    let Some(agent) = agent else {
        return false;
    };
    let Some(version) = agent
        .strip_prefix("claude-code_")
        .and_then(|value| value.split('_').next())
    else {
        return true;
    };
    let mut parts = version.split('-').map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) => {
            (major, minor, patch) >= FIRST_SUPPORTED
        }
        _ => true,
    }
}

/// Select the wake path from the mod's running helper, not from installed files.
/// Every prompt checks again, so a plugin turned off later is noticed too.
pub(super) fn route(directory: &Path) -> Result<Route> {
    route_for(
        directory,
        std::env::var("AI_AGENT").ok().as_deref(),
        MOD_START,
    )
}

fn route_for(directory: &Path, agent: Option<&str>, timeout: Duration) -> Result<Route> {
    if serving(directory)? {
        return Ok(Route::Mod);
    }
    if !supported(agent) {
        return Ok(Route::Hooks);
    }
    Ok(
        match Changes::watch(directory)?.wait(timeout, || Ok(serving(directory)?.then_some(())))? {
            Some(_) => Route::Mod,
            None => Route::Unavailable,
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    id: String,
    outcome: AgentWakeOutcome,
}

/// One line from the mod.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    /// What Claude did with the offered wake.
    Receipt(Settlement),
    /// The wake named here is settled and the mod still wants more.
    Next(String),
}

#[derive(Default)]
struct Phase {
    offering: bool,
    closed: bool,
}

/// Native text is only a diagnostic: keep it bounded and free of control bytes.
fn bounded(outcome: AgentWakeOutcome) -> AgentWakeOutcome {
    let clean = |reason: String| -> String {
        reason
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_REASON)
            .collect()
    };
    match outcome {
        AgentWakeOutcome::Accepted => AgentWakeOutcome::Accepted,
        AgentWakeOutcome::Failed { reason } => AgentWakeOutcome::Failed {
            reason: clean(reason),
        },
        AgentWakeOutcome::Unknown { reason } => AgentWakeOutcome::Unknown {
            reason: clean(reason),
        },
    }
}

/// End the helper now if it is idle, or right after its outstanding receipt.
fn retire(phase: &Mutex<Phase>, close: &impl Fn()) {
    let mut phase = phase.lock().expect("wake phase lock");
    phase.closed = true;
    if !phase.offering {
        close();
    }
}

/// Retire this helper as soon as another one owns the launch. Its subscription
/// blocks in the daemon, so checking between claims would be too late.
fn follow_ownership(
    directory: &Path,
    owner: String,
    phase: Arc<Mutex<Phase>>,
    close: Arc<impl Fn() + Send + Sync + 'static>,
) -> Result<()> {
    let changes = Changes::watch(directory)?;
    let directory = directory.to_owned();
    std::thread::spawn(move || {
        while let Ok(None) = changes.wait(OWNER_WAIT, || {
            Ok((read(&directory, OWNER)?.as_deref() != Some(&owner)).then_some(()))
        }) {}
        retire(&phase, &*close);
    });
    Ok(())
}

fn messages(
    input: impl Read + Send + 'static,
    phase: Arc<Mutex<Phase>>,
    close: Arc<impl Fn() + Send + Sync + 'static>,
) -> Receiver<Message> {
    let (sender, receiver) = sync_channel(1);
    std::thread::spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let mut line = Vec::new();
            let count = input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line);
            if !matches!(count, Ok(1..)) || line.last() != Some(&b'\n') {
                break;
            }
            let Ok(message) = serde_json::from_slice(&line) else {
                break;
            };
            if sender.send(message).is_err() {
                break;
            }
        }
        // A settlement already sent is still reported before the helper exits.
        drop(sender);
        retire(&phase, &*close);
    });
    receiver
}

/// Serve the mod until it closes our input, another helper replaces this one,
/// or the launch no longer accepts the receiver.
pub(super) fn run(capture: &Capture, capture_file: &Path) -> Result<()> {
    let directory = capture_file
        .parent()
        .context("Claude wake credentials have no parent")?;
    // An idle subscription blocks in the daemon; exiting is its cancellation.
    serve(
        capture,
        directory,
        std::io::stdin(),
        &mut std::io::stdout(),
        || std::process::exit(0),
    )
}

fn serve(
    capture: &Capture,
    directory: &Path,
    input: impl Read + Send + 'static,
    output: &mut impl Write,
    close: impl Fn() + Send + Sync + 'static,
) -> Result<()> {
    let changes = Changes::watch(directory)?;
    let phase = Arc::new(Mutex::new(Phase::default()));
    let close = Arc::new(close);
    let messages = messages(input, Arc::clone(&phase), Arc::clone(&close));
    let owner = uuid::Uuid::new_v4().to_string();
    let _serving = take_ownership(directory, &owner)?;
    follow_ownership(directory, owner.clone(), Arc::clone(&phase), close)?;
    let owned = || Ok::<_, anyhow::Error>(read(directory, OWNER)?.as_deref() == Some(&owner));
    let mut send = |value: Value| -> Result<()> {
        writeln!(output, "{value}")?;
        output.flush().context("write to the Claude wake mod")
    };

    let mut session = changes
        .wait(MOD_START, || read(directory, SESSION))?
        .context("Claude did not bind a conversation for native wakes")?;
    let mut rejected = false;
    loop {
        let result = receive(
            capture,
            directory,
            &session,
            &phase,
            &messages,
            &owned,
            &mut send,
            &mut rejected,
        );
        let Err(error) = result else {
            return Ok(());
        };
        if !owned()? || phase.lock().expect("wake phase lock").closed {
            return Ok(());
        }
        // Binding revokes the old receiver just before the hook publishes the
        // new conversation, so give that publication a moment to appear.
        let next = changes.wait(REBIND, || {
            Ok(read(directory, SESSION)?.filter(|next| *next != session))
        })?;
        match next {
            Some(next) => session = next,
            None if rejected => return Err(error),
            None => {}
        }
        rejected = true;
        if !owned()? {
            return Ok(());
        }
    }
}

/// Hold one receiver for one conversation. Returns `Ok` only when the mod closed.
#[allow(clippy::too_many_arguments)]
fn receive(
    capture: &Capture,
    directory: &Path,
    session: &str,
    phase: &Mutex<Phase>,
    messages: &Receiver<Message>,
    owned: &impl Fn() -> Result<bool>,
    send: &mut impl FnMut(Value) -> Result<()>,
    rejected: &mut bool,
) -> Result<()> {
    // Registering this process, not Claude, retires the receiver and its unsettled
    // claim with the helper instead of holding later wakes until the claim expires.
    let registered = agent::retry_busy(|| {
        let _turn = registration_turn(directory)?;
        ensure!(owned()?, "a newer Claude wake helper owns this launch");
        agent::call_request(
            capture,
            json!({"method":"receiver_register","session_id":session,"mode":"active_turn","pid":std::process::id()}),
        )
    })?;
    let receiver = registered["receiver_id"]
        .as_str()
        .context("receiver registration omitted ID")?;
    send(json!({"ready":session}))?;
    loop {
        ensure!(owned()?, "a newer Claude wake helper owns this launch");
        let event = agent::call_request_retrying_busy(
            capture,
            &json!({"method":"receiver_subscribe","receiver_id":receiver,"wait_ms":25000}),
        )?;
        *rejected = false;
        let pointer = &event["notification"];
        if pointer.is_null() {
            continue;
        }
        let text = claude_inbox::pointer_text(pointer)?;
        let id = pointer["notification_id"]
            .as_str()
            .context("missing notification ID")?;
        // The claim can be revoked between the daemon's answer and this offer.
        let valid = agent::call_request_retrying_busy(
            capture,
            &json!({"method":"wake_validate","receiver_id":receiver,"notification_id":id,"generation":pointer["generation"]}),
        )?;
        if valid["current"] != true {
            continue;
        }
        ensure!(owned()?, "a newer Claude wake helper owns this launch");
        {
            let mut phase = phase.lock().expect("wake phase lock");
            if phase.closed {
                return Ok(());
            }
            phase.offering = true;
        }
        // The daemon has already consumed this work and calls it unknown unless
        // we report otherwise, so a crash after this write can't replay it.
        send(json!({"wake":{"id":id,"session_id":session,"text":text}}))?;
        let outcome = match messages.recv() {
            Ok(Message::Receipt(settlement)) if settlement.id == id => bounded(settlement.outcome),
            Ok(_) => bail!("Claude wake mod answered for a different wake"),
            Err(_) => AgentWakeOutcome::Unknown {
                reason: "the Claude wake mod ended before Claude confirmed the wake".into(),
            },
        };
        // The daemon answers `recorded: false` once the claim's lease has expired.
        // It has already kept the wake as unknown, which stays its outcome.
        let reported = agent::call_request_retrying_busy(
            capture,
            &json!({"method":"wake_outcome","receiver_id":receiver,"notification_id":id,"generation":pointer["generation"],"outcome":outcome}),
        );
        let closed = {
            let mut phase = phase.lock().expect("wake phase lock");
            phase.offering = false;
            phase.closed
        };
        if closed {
            return reported.map(drop);
        }
        // Stop can overtake the receipt, so only the mod knows whether to go on.
        // This also precedes registering again after a failed report.
        send(json!({"settled":id}))?;
        match messages.recv() {
            Ok(Message::Next(settled)) if settled == id => {}
            Ok(_) => bail!("Claude wake mod continued from a different wake"),
            Err(_) => return Ok(()),
        }
        reported?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        AgentRequest, CaptureGrant, HarnessKind, Operation, Request, Response, wire,
    };
    use std::{
        os::unix::net::{UnixListener, UnixStream},
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc::{Sender, channel},
        },
    };

    const WAIT: Duration = Duration::from_secs(8);

    /// Daemon stand-in: one receiver at a time, revoked by a rebind, and each
    /// queued wake claimable once.
    struct Daemon {
        root: tempfile::TempDir,
        wakes: Sender<&'static str>,
        calls: Receiver<String>,
        revoked: Arc<AtomicBool>,
        busy: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl Daemon {
        fn start() -> Self {
            let root = tempfile::tempdir().unwrap();
            let listener = UnixListener::bind(root.path().join("daemon.sock")).unwrap();
            listener.set_nonblocking(true).unwrap();
            let (wakes, pending) = channel::<&'static str>();
            let (log, calls) = channel();
            let revoked = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let busy = Arc::new(AtomicBool::new(false));
            let (revoke, stopped) = (Arc::clone(&revoked), Arc::clone(&stop));
            let refuse = Arc::clone(&busy);
            let server = std::thread::spawn(move || {
                let mut codec = wire::Codec::new();
                while !stopped.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let bytes =
                        wire::read_frame(&mut stream, wire::Kind::Request, wire::MAX_REQUEST)
                            .unwrap();
                    let request: Request = wire::decode_request(&bytes).unwrap();
                    let Operation::Agent { request, .. } = request.operation else {
                        panic!("unexpected fixture operation");
                    };
                    let mut failure = None;
                    let result = match request {
                        AgentRequest::ReceiverRegister { .. } if refuse.load(Ordering::Acquire) => {
                            log.send("busy".into()).unwrap();
                            failure = Some(bkpr_protocol::RequestFailure::Busy {
                                target_id: "fixture".into(),
                            });
                            None
                        }
                        // A wake named "revoked" loses its claim before the offer; one
                        // named "expired" outlives its lease.
                        AgentRequest::WakeValidate {
                            notification_id, ..
                        } => Some(json!({"current": notification_id != "revoked"})),
                        AgentRequest::ReceiverRegister {
                            session_id, pid, ..
                        } => {
                            assert_eq!(pid, std::process::id());
                            revoke.store(false, Ordering::Release);
                            log.send(format!("register {session_id}")).unwrap();
                            Some(json!({"receiver_id":"receiver"}))
                        }
                        AgentRequest::ReceiverSubscribe { .. } => loop {
                            if revoke.load(Ordering::Acquire) || stopped.load(Ordering::Acquire) {
                                break None;
                            }
                            if let Ok(id) = pending.recv_timeout(Duration::from_millis(2)) {
                                break Some(json!({"notification":{
                                    "notification_id":id, "generation":1,
                                    "channel_wake":{"batch_id":id,"channel_id":"channel","pending_count":1}
                                }}));
                            }
                        },
                        AgentRequest::WakeOutcome {
                            notification_id,
                            outcome,
                            ..
                        } => {
                            let outcome = serde_json::to_value(outcome).unwrap();
                            log.send(format!(
                                "{notification_id} {}",
                                outcome["state"].as_str().unwrap()
                            ))
                            .unwrap();
                            Some(json!({"recorded": notification_id != "expired"}))
                        }
                        _ => panic!("unexpected fixture request"),
                    };
                    let response = Response {
                        version: bkpr_protocol::PROTOCOL_VERSION,
                        ok: result.is_some(),
                        error: result.is_none().then(|| "receiver revoked".into()),
                        result: result.map(Into::into),
                        failure,
                    };
                    let bytes = codec.encode_response(&response).unwrap();
                    let _ = wire::write_frame(&mut stream, wire::Kind::Response, bytes);
                }
            });
            Self {
                root,
                wakes,
                calls,
                revoked,
                busy,
                stop,
                server: Some(server),
            }
        }

        fn call(&self) -> String {
            self.calls.recv_timeout(WAIT).unwrap()
        }

        fn helper(&self) -> Helper {
            let (input, theirs) = UnixStream::pair().unwrap();
            let (output, mut out) = UnixStream::pair().unwrap();
            output.set_read_timeout(Some(WAIT)).unwrap();
            let capture = Capture {
                grant: CaptureGrant {
                    launch_id: "launch".into(),
                    token: "token".into(),
                    pane_id: "pane".into(),
                    kind: HarnessKind::Claude,
                },
                program: PathBuf::from("/unused/bkpr"),
                socket: self.root.path().join("daemon.sock"),
                revoke_on_drop: false,
                ended: AtomicBool::new(false),
            };
            let directory = self.root.path().to_owned();
            let (done, result) = channel();
            let (closed, idle_close) = channel();
            std::thread::spawn(move || {
                let _ = done.send(serve(&capture, &directory, theirs, &mut out, move || {
                    let _ = closed.send(());
                }));
            });
            Helper {
                input: Some(input),
                output: BufReader::new(output),
                result,
                idle_close,
            }
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = self.server.take().unwrap().join();
        }
    }

    struct Helper {
        input: Option<UnixStream>,
        output: BufReader<UnixStream>,
        result: Receiver<Result<()>>,
        idle_close: Receiver<()>,
    }

    impl Helper {
        fn line(&mut self) -> Value {
            let mut line = String::new();
            self.output.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }

        fn settle(&mut self, id: &str, outcome: Value) {
            writeln!(
                self.input.as_mut().unwrap(),
                "{}",
                json!({"receipt":{"id":id,"outcome":outcome}})
            )
            .unwrap();
        }

        fn proceed(&mut self, id: &str) {
            assert_eq!(self.line(), json!({"settled":id}));
            writeln!(self.input.as_mut().unwrap(), "{}", json!({"next":id})).unwrap();
        }
    }

    #[test]
    fn wakes_are_offered_one_at_a_time_and_keep_the_native_receipt() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        assert_eq!(helper.line(), json!({"ready":"one"}));
        assert_eq!(daemon.call(), "register one");
        daemon.wakes.send("a").unwrap();
        daemon.wakes.send("b").unwrap();
        let wake = helper.line();
        assert_eq!(
            wake,
            json!({"wake":{"id":"a","session_id":"one",
                "text":r#"{"channel_wake":{"batch_id":"a","channel_id":"channel","pending_count":1}}"#}})
        );
        helper.settle("a", json!({"state":"accepted"}));
        assert_eq!(daemon.call(), "a accepted");
        helper.proceed("a");
        assert_eq!(helper.line()["wake"]["id"], "b");
        helper.settle("b", json!({"state":"failed","reason":"dropped\u{1b}"}));
        assert_eq!(daemon.call(), "b failed");
    }

    #[test]
    fn closing_an_idle_helper_cancels_its_subscription() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        helper.line();
        drop(helper.input.take());
        helper.idle_close.recv_timeout(WAIT).unwrap();
    }

    #[test]
    fn a_mod_lost_during_an_offer_leaves_an_unknown_receipt() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        helper.line();
        daemon.call();
        daemon.wakes.send("a").unwrap();
        helper.line();
        drop(helper.input.take());
        assert_eq!(daemon.call(), "a unknown");
        helper.result.recv_timeout(WAIT).unwrap().unwrap();
        assert!(helper.idle_close.try_recv().is_err());
    }

    #[test]
    fn a_settlement_sent_just_before_closing_is_still_reported() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        helper.line();
        daemon.call();
        daemon.wakes.send("a").unwrap();
        helper.line();
        helper.settle("a", json!({"state":"failed","reason":"stopped"}));
        drop(helper.input.take());
        assert_eq!(daemon.call(), "a failed");
    }

    #[test]
    fn the_receiver_follows_the_bound_conversation() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        helper.line();
        daemon.call();
        daemon.revoked.store(true, Ordering::Release);
        conversation_bound(daemon.root.path(), "two").unwrap();
        assert_eq!(helper.line(), json!({"ready":"two"}));
        assert_eq!(daemon.call(), "register two");
        daemon.wakes.send("a").unwrap();
        assert_eq!(helper.line()["wake"]["session_id"], "two");
    }

    #[test]
    fn a_replaced_helper_retires_without_taking_the_receiver_back() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut old = daemon.helper();
        old.line();
        daemon.call();
        publish(daemon.root.path(), OWNER, "newer").unwrap();
        daemon.revoked.store(true, Ordering::Release);
        old.result.recv_timeout(WAIT).unwrap().unwrap();
        assert!(daemon.calls.try_recv().is_err());
    }

    #[test]
    fn a_replaced_helper_cannot_register_after_its_successor() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        daemon.busy.store(true, Ordering::Release);
        let old = daemon.helper();
        assert_eq!(daemon.call(), "busy");
        let _successor = take_ownership(daemon.root.path(), "newer").unwrap();
        while daemon.calls.try_recv().is_ok() {}
        daemon.busy.store(false, Ordering::Release);
        old.result.recv_timeout(WAIT).unwrap().unwrap();
        assert!(daemon.calls.try_recv().is_err());
    }

    #[test]
    fn a_wake_pending_at_stop_is_left_for_the_next_helper() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut stopped = daemon.helper();
        stopped.line();
        daemon.call();
        daemon.wakes.send("a").unwrap();
        daemon.wakes.send("b").unwrap();
        stopped.line();
        stopped.settle("a", json!({"state":"accepted"}));
        assert_eq!(daemon.call(), "a accepted");
        assert_eq!(stopped.line(), json!({"settled":"a"}));
        drop(stopped.input.take());
        stopped.result.recv_timeout(WAIT).unwrap().unwrap();
        let mut next = daemon.helper();
        next.line();
        assert_eq!(next.line()["wake"]["id"], "b");
    }

    #[test]
    fn a_successor_cancels_an_idle_subscription_and_the_next_claim() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut idle = daemon.helper();
        idle.line();
        daemon.call();
        let _successor = take_ownership(daemon.root.path(), "newer").unwrap();
        idle.idle_close.recv_timeout(WAIT).unwrap();

        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut busy = daemon.helper();
        busy.line();
        daemon.call();
        daemon.wakes.send("a").unwrap();
        daemon.wakes.send("b").unwrap();
        busy.line();
        let _successor = take_ownership(daemon.root.path(), "newer").unwrap();
        busy.settle("a", json!({"state":"accepted"}));
        assert_eq!(daemon.call(), "a accepted");
        // The mod may still send leave to go on, but the helper no longer owns the launch.
        let _ = writeln!(busy.input.as_mut().unwrap(), "{}", json!({"next":"a"}));
        busy.result.recv_timeout(WAIT).unwrap().unwrap();
        assert!(daemon.calls.try_recv().is_err());
    }

    #[test]
    fn a_revoked_claim_is_never_offered_and_an_expired_one_never_repeated() {
        let daemon = Daemon::start();
        conversation_bound(daemon.root.path(), "one").unwrap();
        let mut helper = daemon.helper();
        helper.line();
        daemon.call();
        for wake in ["revoked", "expired", "next"] {
            daemon.wakes.send(wake).unwrap();
        }
        assert_eq!(helper.line()["wake"]["id"], "expired");
        helper.settle("expired", json!({"state":"accepted"}));
        assert_eq!(daemon.call(), "expired accepted");
        helper.proceed("expired");
        assert_eq!(helper.line()["wake"]["id"], "next");
    }

    #[test]
    fn hooks_are_used_only_where_claude_cannot_run_the_mod() {
        let root = tempfile::tempdir().unwrap();
        let route = |agent| route_for(root.path(), agent, Duration::from_millis(20)).unwrap();
        for old in [None, Some("claude-code_2-1-335_harness")] {
            assert_eq!(route(old), Route::Hooks);
        }
        for current in [
            "claude-code_2-1-336_harness",
            "claude-code_3-0-0_agent",
            "claude-code_dev_harness",
            "someone-elses-agent",
        ] {
            assert_eq!(route(Some(current)), Route::Unavailable, "{current}");
        }
        let current = || route(Some("claude-code_2-1-357_harness"));
        let helper = replace(root.path(), OWNER, "helper", true).unwrap();
        assert_eq!(current(), Route::Mod);
        drop(helper);
        assert_eq!(current(), Route::Unavailable);
    }
}
