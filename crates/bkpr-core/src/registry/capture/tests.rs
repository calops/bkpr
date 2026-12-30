//! Owned, local process/PTY fixtures; no provider or installed harness is invoked.
use super::*;
use std::{
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Child, Command, Stdio},
    time::Instant,
};

fn wire(socket: &Path, operation: Operation) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    if matches!(&operation, Operation::HarnessBegin { .. })
        && let Some(home) = fixture_home()
    {
        fs::write(home.join("capture-connected"), b"connected before dispatch").unwrap();
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    wire::write_frame(
        &mut stream,
        wire::Kind::Request,
        wire::Codec::new()
            .encode_request(&Request::new(operation))
            .unwrap(),
    )
    .unwrap();
    let bytes = wire::read_frame(&mut stream, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
    serde_json::to_value(wire::decode_response(&bytes).unwrap()).unwrap()
}
fn await_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture did not produce {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
}
fn fixture_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    (fs::read(home.join("capture-fixture")).ok().as_deref() == Some(b"owned capture fixture"))
        .then_some(home)
}
struct ServerGuard {
    socket: PathBuf,
    worker: Option<thread::JoinHandle<Result<()>>>,
}
impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if let Ok(mut stream) = UnixStream::connect(&self.socket)
                && let Ok(bytes) =
                    wire::Codec::new().encode_request(&Request::new(Operation::Shutdown))
            {
                let _ = wire::write_frame(&mut stream, wire::Kind::Request, bytes);
            }
            let _ = worker.join();
        }
    }
}
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "subprocess-only capture fixture with explicit private HOME"]
fn nested_peer_fixture() {
    let home = fixture_home().expect("nested fixture requires an owned private HOME");
    let token = std::env::var("FIXTURE_CAPTURE_TOKEN")
        .expect("nested fixture requires explicit capability");
    let launch_id = std::env::var("FIXTURE_CAPTURE_LAUNCH").unwrap();
    let socket = PathBuf::from(std::env::var_os("BKPR_SOCKET").unwrap());
    let reply = wire(
        &socket,
        Operation::HarnessEvent {
            launch_id,
            token,
            event: CaptureEvent::Bind {
                conversation_id: "nested-must-not-bind".into(),
                source: ConversationSource::ClaudeHook,
                expected_revision: None,
            },
        },
    );
    fs::write(
        home.join("nested-result.json"),
        serde_json::to_vec(&reply).unwrap(),
    )
    .unwrap();
    assert_eq!(reply["ok"], false);
}

#[test]
#[ignore = "subprocess-only capture fixture with explicit private HOME"]
fn managed_peer_fixture() {
    let home = fixture_home().expect("managed fixture requires an owned private HOME");
    let socket = PathBuf::from(std::env::var_os("BKPR_SOCKET").unwrap());
    let reply = wire(
        &socket,
        Operation::HarnessBegin {
            kind: HarnessKind::Claude,
        },
    );
    assert_eq!(reply["ok"], true, "begin: {reply}");
    let grant: CaptureGrant = serde_json::from_value(reply["result"].clone()).unwrap();
    let recoveries = wire(&socket, Operation::RecoveryList);
    assert!(
        recoveries["result"]["recoveries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|candidate| candidate["pane_id"] != grant.pane_id)
    );
    assert_eq!(
        wire(
            &socket,
            Operation::HarnessContext {
                launch_id: grant.launch_id.clone(),
                token: "0".repeat(64)
            }
        )["ok"],
        false
    );
    let event = |event| Operation::HarnessEvent {
        launch_id: grant.launch_id.clone(),
        token: grant.token.clone(),
        event,
    };
    assert_eq!(
        wire(
            &socket,
            Operation::HarnessBegin {
                kind: HarnessKind::Claude
            }
        )["ok"],
        false
    );
    assert_eq!(
        wire(
            &socket,
            event(CaptureEvent::Bind {
                conversation_id: "wrong-source".into(),
                source: ConversationSource::OmpExtension,
                expected_revision: None,
            })
        )["ok"],
        false
    );
    let native = home.join("native/claude");
    let installed_executable = fs::canonicalize(&native).unwrap();
    assert_eq!(
        installed_executable.file_name().unwrap(),
        "2.1.321",
        "fixture must exercise the installer executable, not a named hard link"
    );
    let nested = home.join("nested/claude");
    // Keep the native process stable by the time the parent samples the OSC
    // report. A replacement binding must not inherit an earlier report.
    let mut child = ChildGuard(Command::new(&native)
        .args(["-c", r#""$1" -c '"$1" --ignored --exact registry::capture::tests::nested_peer_fixture --nocapture --test-threads=1; result=$?; exit "$result"' nested "$2" || exit "$?"; "$HOME/runtime/node" -c 'printf ready > "$HOME/runtime-ready"; IFS= read -r hold' <&0 & printf ready > "$HOME/native-ready"; while [ ! -f "$HOME/start-status" ]; do sleep 0.01; done; printf '\033]7501;state=working:app=claude\007'; IFS= read -r hold"#, "native"])
        .arg(&nested).arg(std::env::current_exe().unwrap())
        .env("FIXTURE_CAPTURE_TOKEN", &grant.token).env("FIXTURE_CAPTURE_LAUNCH", &grant.launch_id)
        .current_dir(home.join("native-cwd"))
        .stdin(Stdio::piped())
        .spawn().unwrap());
    await_file(&home.join("nested-result.json"));
    await_file(&home.join("native-ready"));
    await_file(&home.join("runtime-ready"));
    for id in ["native-one", "native-one", "native-two"] {
        assert_eq!(
            wire(
                &socket,
                event(CaptureEvent::Bind {
                    conversation_id: id.into(),
                    source: ConversationSource::ClaudeHook,
                    expected_revision: None,
                })
            )["ok"],
            true
        );
    }
    let context = || {
        wire(
            &socket,
            Operation::HarnessContext {
                launch_id: grant.launch_id.clone(),
                token: grant.token.clone(),
            },
        )
    };
    assert_eq!(context()["result"]["session_id"], "native-two");
    assert_eq!(
        wire(
            &socket,
            event(CaptureEvent::Bind {
                conversation_id: "native-two".into(),
                source: ConversationSource::ClaudeHook,
                expected_revision: None,
            })
        )["ok"],
        true
    );
    for id in ["wrong-conversation", "native-two", "native-two"] {
        assert_eq!(
            wire(
                &socket,
                event(CaptureEvent::PromptSubmitted {
                    conversation_id: id.into(),
                    source: ConversationSource::ClaudeHook,
                })
            )["ok"],
            id == "native-two"
        );
    }
    fs::write(home.join("start-status"), b"ready").unwrap();
    let ready = home.join("ready.tmp");
    fs::write(&ready, serde_json::to_vec(&json!({"launch_id":grant.launch_id,"native_pid":child.0.id(),"context":context()["result"]})).unwrap()).unwrap();
    fs::rename(ready, home.join("ready.json")).unwrap();
    if home.join("test-rebind-enabled").exists() {
        await_file(&home.join("rebind"));
        assert_eq!(
            wire(
                &socket,
                event(CaptureEvent::Bind {
                    conversation_id: "native-three".into(),
                    source: ConversationSource::ClaudeHook,
                    expected_revision: None,
                })
            )["ok"],
            true
        );
        fs::write(home.join("rebound"), b"authenticated binding committed").unwrap();
    }
    await_file(&home.join("background"));
    let mut background = ChildGuard(
        Command::new("/bin/sh")
            .args(["-c", "exec sleep 60"])
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let terminal = std::io::stdin();
    bkpr_unix::set_signal_action(bkpr_unix::Signal::TTOU, bkpr_unix::SignalAction::Ignore).unwrap();
    let group = rustix::process::Pid::from_child(&background.0);
    rustix::termios::tcsetpgrp(&terminal, group).unwrap();
    assert_eq!(context()["result"]["active"], false);
    fs::write(home.join("background-ready"), b"ready").unwrap();
    await_file(&home.join("restore"));
    rustix::termios::tcsetpgrp(&terminal, rustix::process::getpgrp()).unwrap();
    let _ = background.0.kill();
    let _ = background.0.wait();
    // Ordinary output after reactivation must not resurrect the old engine OSC cache.
    println!("RESTORED WITHOUT NEW OSC");
    fs::write(home.join("restored"), b"ready").unwrap();
    await_file(&home.join("end"));
    assert_eq!(wire(&socket, event(CaptureEvent::End))["ok"], true);
    if home.join("end-handshake").exists() {
        fs::write(home.join("end-accepted"), b"accepted").unwrap();
        await_file(&home.join("continue-end"));
    }
    assert_eq!(
        wire(
            &socket,
            event(CaptureEvent::Bind {
                conversation_id: "late".into(),
                source: ConversationSource::ClaudeHook,
                expected_revision: None,
            })
        )["ok"],
        false
    );
    let _ = child.0.kill();
    let _ = child.0.wait();
    fs::write(home.join("ended"), b"ready").unwrap();
}

struct Fixture {
    registry: Registry,
    _root: tempfile::TempDir,
    socket: PathBuf,
    home: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let socket = root.path().join("capture.sock");
        let home = root.path().join("home");
        crate::prepare_home(&home).unwrap();
        fs::write(home.join("capture-fixture"), b"owned capture fixture").unwrap();
        for dir in [
            "native",
            "nested",
            "runtime",
            "native/share/claude/versions",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::copy("/bin/sh", home.join("native/share/claude/versions/2.1.321")).unwrap();
        std::os::unix::fs::symlink("share/claude/versions/2.1.321", home.join("native/claude"))
            .unwrap();
        fs::copy("/bin/sh", home.join("nested/claude")).unwrap();
        fs::copy("/bin/sh", home.join("runtime/node")).unwrap();
        fs::create_dir(home.join("native-cwd")).unwrap();
        fs::create_dir(home.join("launchers")).unwrap();
        Self {
            registry,
            _root: root,
            socket,
            home,
        }
    }
    fn launcher(&self, name: &str) -> PathBuf {
        let path = self.home.join("launchers").join(name);
        if !path.exists() {
            std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &path).unwrap();
        }
        path
    }
    fn snapshot(&self, pane_id: &str) -> PaneSnapshot {
        serde_json::from_value(
            self.registry
                .request(Request::new(Operation::Pane {
                    pane_id: pane_id.into(),
                    request: PaneRequest::Inspect,
                }))
                .unwrap()
                .into_json()
                .unwrap(),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.registry.shutdown();
    }
}

#[test]
fn authenticated_capture_bootstrap_lifecycle_and_startup_status() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let bound = crate::transport::bind(&fixture.socket).unwrap();
    registry
        .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
        .unwrap();
    // Deterministic observation boundaries: assertions invoke the production observation path.
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let wrapper = fixture.launcher("claude");
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *registry.inner.persist_barrier.lock().unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let request = Request::new(Operation::PaneSpawn { workspace_id: None, window_id: None, expected_revision: None, panes: vec![PaneSpawnEntry { reference: "pane".into(), spec: PaneSpawnSpec {
        argv: vec!["/bin/sh".into(), "-c".into(), "\"$1\" run claude --ignored --exact registry::capture::tests::managed_peer_fixture --nocapture --test-threads=1; printf RETURNED; exec sleep 60".into(), "fixture".into(), wrapper.to_str().unwrap().into()],
        cwd: fixture.home.clone(), home: fixture.home.clone(), title: None, isolated_environment: true,
        size: Size { cols: 80, rows: 24, cell_width: 8, cell_height: 16 },
    } }], layout: None });
    let spawning_registry = registry.clone();
    let spawning = thread::spawn(move || spawning_registry.request(request));
    entered_rx.recv_timeout(Duration::from_secs(8)).unwrap();
    await_file(&fixture.home.join("capture-connected"));
    // The wrapper's connect succeeded while its pane was still uncommitted.
    resume.send(()).unwrap();
    let result = spawning.join().unwrap().unwrap().into_json().unwrap();
    let pane_id = result["pane_id"].as_str().unwrap().to_owned();
    {
        let _transaction = registry.inner.transaction.lock().unwrap();
        let mut previous = registry.inner.state.lock().unwrap().record.clone();
        previous.recoveries.insert(
            pane_id.clone(),
            HarnessRecovery {
                kind: HarnessKind::Claude,
                conversation_id: "obsolete-before-fresh-begin".into(),
                cwd: fixture.home.clone(),
            },
        );
        previous.registry.revision = next_revision(previous.registry.revision).unwrap();
        commit(&registry.inner, previous, |_| {}).unwrap();
    }
    // The initial wrapper has already been allowed to connect, before dispatch starts.
    let server_registry = registry.clone();
    let mut server = ServerGuard {
        socket: fixture.socket.clone(),
        worker: Some(thread::spawn(move || bound.serve(server_registry))),
    };
    await_file(&fixture.home.join("ready.json"));
    let ready: Value =
        serde_json::from_slice(&fs::read(fixture.home.join("ready.json")).unwrap()).unwrap();
    let launch_id = ready["launch_id"].as_str().unwrap();
    let grant = registry.inner.captures.lock().unwrap().launches[launch_id]
        .grant
        .clone();
    let deadline = Instant::now() + Duration::from_secs(8);
    let before = loop {
        let snapshot = fixture.snapshot(&pane_id);
        if !snapshot.program_status.is_empty() {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "startup OSC was not published");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        before.program_status.len(),
        1,
        "native emitted startup status only once"
    );
    assert_eq!(before.program_status[0].state, "working");
    registry.observe_processes();
    let snapshot = registry.snapshot().unwrap();
    let info = snapshot
        .panes
        .iter()
        .find(|p| p.id == pane_id)
        .unwrap()
        .harness
        .as_ref()
        .unwrap();
    assert_eq!(info.pid, ready["native_pid"].as_u64().unwrap() as u32);
    assert_eq!(info.cwd, fixture.home.join("native-cwd"));
    assert_eq!(
        ready["context"]["cwd"],
        fixture.home.join("native-cwd").to_str().unwrap(),
        "native context must not report the supervisor's original CWD"
    );
    assert_eq!(
        info.managed
            .as_ref()
            .unwrap()
            .conversation
            .as_ref()
            .unwrap()
            .generation,
        2
    );
    assert!(
        info.managed
            .as_ref()
            .unwrap()
            .first_prompt_submitted_at_ms
            .is_some()
    );
    assert_eq!(
        snapshot
            .panes
            .iter()
            .find(|p| p.id == pane_id)
            .unwrap()
            .harness_status
            .as_ref()
            .map(|status| status.state.as_str()),
        Some("working"),
        "initial managed-child handoff must preserve the registry summary atomically"
    );
    let after = fixture.snapshot(&pane_id);
    assert_eq!(
        after.program_identity,
        Some(ProcessIdentity {
            pid: info.pid,
            birth: info.birth.clone()
        })
    );
    assert_eq!(
        after.program_status, before.program_status,
        "first native-child discovery must preserve startup OSC"
    );
    registry.observe_processes_with(|panes| {
        Some(
            panes
                .iter()
                .map(|(_, _, root)| (root.pid, root.clone()))
                .collect(),
        )
    });
    let after_omission = fixture.snapshot(&pane_id);
    assert_eq!(after_omission.program_identity, after.program_identity);
    assert_eq!(after_omission.program_status, after.program_status);

    let serialized = serde_json::to_string(&snapshot).unwrap();
    assert!(!serialized.contains(&grant.token));
    let durable = fs::read_to_string(fixture._root.path().join("registry.json")).unwrap();
    assert!(!durable.contains(&grant.token) && !durable.contains(&grant.launch_id));
    let saved: Value = serde_json::from_str(&durable).unwrap();
    assert_eq!(
        saved["recoveries"][&pane_id]["conversation_id"],
        "native-two"
    );
    assert_eq!(
        saved["recoveries"][&pane_id]["cwd"],
        fixture.home.join("native-cwd").to_str().unwrap()
    );
    assert_eq!(
        wire(
            &fixture.socket,
            Operation::HarnessEvent {
                launch_id: grant.launch_id.clone(),
                token: grant.token.clone(),
                event: CaptureEvent::End
            }
        )["ok"],
        false,
        "a stolen token from outside root lineage is not authority"
    );
    let launch = registry.inner.captures.lock().unwrap().launches[launch_id].clone();
    let stale = Peer {
        pid: launch.root.pid,
        uid: rustix::process::geteuid().as_raw(),
        birth: "stale birth".into(),
    };
    assert!(harness::validate_callback(&stale, &launch).is_err());
    let current = Peer {
        birth: launch.root.identity.clone(),
        ..stale
    };
    let replaced = Launch {
        root: Process {
            identity: "reused root PID".into(),
            ..launch.root.clone()
        },
        ..launch.clone()
    };
    assert!(harness::validate_callback(&current, &replaced).is_err());
    let other = registry
        .request(Request::new(Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()],
                    cwd: fixture.home.clone(),
                    home: fixture.home.clone(),
                    title: None,
                    isolated_environment: true,
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                },
            }],
            layout: None,
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let other_id = other["pane_id"].as_str().unwrap();
    let other_pid = fixture.snapshot(other_id).pid.unwrap() as i32;
    let other_process = proc::process(other_pid).unwrap().unwrap();
    let other_peer = Peer {
        pid: other_pid,
        uid: rustix::process::geteuid().as_raw(),
        birth: other_process.identity,
    };
    assert!(
        registry
            .request_authenticated(
                Request::new(Operation::HarnessContext {
                    launch_id: grant.launch_id.clone(),
                    token: grant.token.clone()
                }),
                &other_peer
            )
            .is_err(),
        "another pane cannot borrow a stolen capability"
    );
    assert!(
        registry
            .request(Request::new(Operation::HarnessBegin {
                kind: HarnessKind::Claude
            }))
            .is_err()
    );
    fs::write(fixture.home.join("background"), b"go").unwrap();
    await_file(&fixture.home.join("background-ready"));
    registry.observe_processes_with(|_| Some(HashMap::new()));
    assert!(registry.snapshot().unwrap().panes[0].harness.is_none());
    assert!(
        registry.snapshot().unwrap().panes[0]
            .harness_status
            .is_none()
    );
    assert!(
        registry.snapshot().unwrap().panes[0]
            .harness_status_changed_at_ms
            .is_none()
    );
    assert!(fixture.snapshot(&pane_id).program_status.is_empty());
    assert!(
        registry
            .inner
            .captures
            .lock()
            .unwrap()
            .launches
            .contains_key(launch_id),
        "background retains private root authority"
    );
    fs::write(fixture.home.join("restore"), b"go").unwrap();
    await_file(&fixture.home.join("restored"));
    registry.observe_processes();
    assert!(registry.snapshot().unwrap().panes[0].harness.is_some());
    assert!(
        registry.snapshot().unwrap().panes[0]
            .harness_status
            .is_none()
    );
    assert!(
        registry.snapshot().unwrap().panes[0]
            .harness_status_changed_at_ms
            .is_none()
    );
    assert!(
        fixture.snapshot(&pane_id).program_status.is_empty(),
        "old OSC must not resurrect after foreground return"
    );
    fs::write(fixture.home.join("end-handshake"), b"enabled").unwrap();
    fs::write(fixture.home.join("end"), b"go").unwrap();
    await_file(&fixture.home.join("end-accepted"));
    assert!(
        registry.snapshot().unwrap().panes[0].harness.is_none(),
        "authenticated End must immediately clear the managed harness without another observation"
    );
    fs::write(fixture.home.join("continue-end"), b"go").unwrap();
    await_file(&fixture.home.join("ended"));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        registry.observe_processes();
        if registry.snapshot().unwrap().panes[0].harness.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "return to shell retained harness identity"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        registry.snapshot().unwrap().panes[0].status,
        PaneStatus::Running
    );
    assert_eq!(
        registry
            .snapshot()
            .unwrap()
            .panes
            .iter()
            .find(|p| p.id == pane_id)
            .unwrap()
            .foreground_cwd
            .as_ref(),
        Some(&fixture.home)
    );
    assert!(registry.inner.captures.lock().unwrap().launches.is_empty());
    assert!(fixture.snapshot(&pane_id).program_status.is_empty());
    let saved = registry.recovery_candidates().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].harness.conversation_id, "native-two");
    assert_eq!(saved[0].status, RecoveryStatus::Unavailable);
    assert_eq!(wire(&fixture.socket, Operation::Shutdown)["ok"], true);
    server.worker.take().unwrap().join().unwrap().unwrap();
}

#[test]
fn restored_foreground_facts_are_stripped_and_metadata_writes_do_not_persist_them() {
    let fixture = Fixture::new();
    let pane = PaneInfo {
        id: Uuid::new_v4().to_string(),
        workspace_id: None,
        window_id: None,
        title: "old".into(),
        status: PaneStatus::Stopped,
        exit_code: None,
        cwd: fixture.home.clone(),
        home: fixture.home.clone(),
        isolated_environment: true,
        project: None,
        harness_status: Some(ProgramStatus {
            state: "working".into(),
            kind: None,
            app: Some("claude".into()),
            message: Some("private-status-must-not-persist".into()),
            id: String::new(),
            title: String::new(),
            progress: None,
        }),
        harness_status_changed_at_ms: Some(123),
        foreground_cwd: Some(fixture.home.clone()),
        harness: Some(HarnessInfo {
            kind: HarnessKind::Claude,
            pid: 123,
            birth: "stale".into(),
            cwd: fixture.home.clone(),
            launch_selector: None,
            durable_integration: Some(false),
            integration_resolved: true,
            managed: Some(ManagedHarness {
                launch_id: "not-live".into(),
                conversation: Some(NativeConversation {
                    id: "private-native-id".into(),
                    source: ConversationSource::ClaudeHook,
                    generation: 1,
                }),
                error: None,
                first_prompt_submitted_at_ms: Some(456),
                model: None,
            }),
        }),
    };
    fixture
        .registry
        .mutate(|r| {
            r.panes.push(pane.clone());
            Ok(())
        })
        .unwrap();
    let bytes = fs::read_to_string(fixture._root.path().join("registry.json")).unwrap();
    assert!(!bytes.contains("private-status-must-not-persist"));
    assert!(!bytes.contains("private-native-id") && !bytes.contains("not-live"));
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    // Simulate older/untrusted on-disk live facts: reopening never adopts them.
    let record = Record {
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
            graphical_panes: Vec::new(),
            chat_panes: Vec::new(),
            revision: 1,
            workspaces: Vec::new(),
            panes: vec![pane],
        },
    };
    fs::write(
        root.path().join("registry.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    fs::set_permissions(
        root.path().join("registry.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let reopened = Registry::open(root.path()).unwrap();
    assert!(reopened.snapshot().unwrap().panes[0].harness.is_none());
    assert!(
        reopened.snapshot().unwrap().panes[0]
            .foreground_cwd
            .is_none()
    );
    assert!(
        reopened.snapshot().unwrap().panes[0]
            .harness_status
            .is_none()
    );
    assert!(
        reopened.snapshot().unwrap().panes[0]
            .harness_status_changed_at_ms
            .is_none()
    );
    assert!(
        !fs::read_to_string(root.path().join("registry.json"))
            .unwrap()
            .contains("private-native-id")
    );
}

#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;

#[test]
fn non_utf8_foreground_cwd_round_trips_without_poisoning_or_persisting_live_facts() {
    use std::os::unix::{ffi::OsStringExt, fs::symlink};
    let fixture = Fixture::new();
    fixture
        .registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let raw = fixture
        .home
        .join(std::ffi::OsString::from_vec(b"directory-\xff".to_vec()));
    fs::create_dir(&raw).unwrap();
    symlink(&raw, fixture.home.join("destination")).unwrap();
    let result = fixture
        .registry
        .request(Request::new(Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "cd destination; exec sleep 60".into(),
                    ],
                    cwd: fixture.home.clone(),
                    home: fixture.home.clone(),
                    title: None,
                    isolated_environment: true,
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                },
            }],
            layout: None,
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let id = result["pane_id"].as_str().unwrap();
    let durable = fs::read(fixture._root.path().join("registry.json")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        fixture.registry.observe_processes();
        if fixture.registry.snapshot().unwrap().panes[0]
            .foreground_cwd
            .as_ref()
            == Some(&raw)
        {
            break;
        }
        assert!(Instant::now() < deadline, "non-UTF8 cwd was not observed");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        fs::read(fixture._root.path().join("registry.json")).unwrap(),
        durable,
        "live observations must not write the durable file"
    );
    for operation in [
        Operation::Inspect,
        Operation::Wait {
            after: fixture.registry.snapshot().unwrap().revision,
            wait_ms: 0,
        },
    ] {
        let value = fixture
            .registry
            .request(Request::new(operation))
            .unwrap()
            .into_json()
            .unwrap();
        let snapshot: RegistryResult = serde_json::from_value(value).unwrap();
        assert_eq!(
            snapshot
                .registry
                .panes
                .iter()
                .find(|p| p.id == id)
                .unwrap()
                .foreground_cwd
                .as_ref(),
            Some(&raw)
        );
    }
    fixture
        .registry
        .request(Request::new(Operation::WorkspaceCreate {
            name: Some("still healthy".into()),
            initial: None,
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        !fs::read_to_string(fixture._root.path().join("registry.json"))
            .unwrap()
            .contains("unix_bytes")
    );
}

#[path = "status_tests.rs"]
mod status_tests;

#[test]
#[ignore = "subprocess-only fast root capture fixture with explicit private HOME"]
fn fast_root_capture_fixture() {
    let home = fixture_home().expect("fast capture fixture requires private HOME");
    let socket = PathBuf::from(std::env::var_os("BKPR_SOCKET").unwrap());
    let reply = wire(
        &socket,
        Operation::HarnessBegin {
            kind: HarnessKind::Claude,
        },
    );
    assert_eq!(reply["ok"], true, "fast root begin: {reply}");
    let grant: CaptureGrant = serde_json::from_value(reply["result"].clone()).unwrap();
    fs::write(home.join("fast-grant"), grant.pane_id.as_bytes()).unwrap();
    await_file(&home.join("fast-end"));
    assert_eq!(
        wire(
            &socket,
            Operation::HarnessEvent {
                launch_id: grant.launch_id,
                token: grant.token,
                event: CaptureEvent::End,
            }
        )["ok"],
        true
    );
    fs::write(home.join("fast-ended"), b"ended").unwrap();
}

#[test]
fn direct_root_capture_begin_waits_for_real_spawn_publication_without_launcher_retry() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    registry
        .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
        .unwrap();
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let wrapper = fixture.launcher("claude");
    let bound = crate::transport::bind(&fixture.socket).unwrap();
    let server_registry = registry.clone();
    let mut server = ServerGuard {
        socket: fixture.socket.clone(),
        worker: Some(thread::spawn(move || bound.serve(server_registry))),
    };
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *registry.inner.persist_barrier.lock().unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let (admitted, admitted_rx) = std::sync::mpsc::sync_channel(1);
    *registry.inner.capture_admission_wait.lock().unwrap() = Some(admitted);
    let request = Request::new(Operation::PaneSpawn {
        workspace_id: None,
        window_id: None,
        expected_revision: None,
        panes: vec![PaneSpawnEntry {
            reference: "pane".into(),
            spec: PaneSpawnSpec {
                argv: vec![
                    wrapper.to_str().unwrap().into(),
                    "run".into(),
                    "claude".into(),
                    "--ignored".into(),
                    "--exact".into(),
                    "registry::capture::tests::fast_root_capture_fixture".into(),
                    "--nocapture".into(),
                    "--test-threads=1".into(),
                ],
                cwd: fixture.home.clone(),
                home: fixture.home.clone(),
                title: None,
                isolated_environment: true,
                size: Size {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
            },
        }],
        layout: None,
    });
    let spawning_registry = registry.clone();
    let spawning = thread::spawn(move || spawning_registry.request(request));
    let publication_blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    let capture_waiting = admitted_rx.recv_timeout(Duration::from_secs(8));
    let premature_grant = fixture.home.join("fast-grant").exists();
    let _ = resume.send(());
    let result = spawning.join().unwrap().unwrap().into_json().unwrap();
    publication_blocked.unwrap();
    capture_waiting.unwrap();
    assert!(!premature_grant);
    await_file(&fixture.home.join("fast-grant"));
    assert_eq!(
        fs::read_to_string(fixture.home.join("fast-grant")).unwrap(),
        result["pane_id"].as_str().unwrap()
    );
    fs::write(fixture.home.join("fast-end"), b"end").unwrap();
    await_file(&fixture.home.join("fast-ended"));
    assert_eq!(wire(&fixture.socket, Operation::Shutdown)["ok"], true);
    server.worker.take().unwrap().join().unwrap().unwrap();
}

#[test]
fn stale_observation_cannot_replace_newer_authenticated_native_binding() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    fs::write(
        fixture.home.join("test-rebind-enabled"),
        b"owned rebind fixture",
    )
    .unwrap();
    registry
        .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
        .unwrap();
    // Control the observation/write boundary, not authentication or process evidence.
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let bound = crate::transport::bind(&fixture.socket).unwrap();
    let server_registry = registry.clone();
    let _server = ServerGuard {
        socket: fixture.socket.clone(),
        worker: Some(thread::spawn(move || bound.serve(server_registry))),
    };
    let wrapper = fixture.launcher("claude");
    let result = registry.request(Request::new(Operation::PaneSpawn { workspace_id: None, window_id: None, expected_revision: None, panes: vec![PaneSpawnEntry { reference: "pane".into(), spec: PaneSpawnSpec {
        argv: vec![
            "/bin/sh".into(), "-c".into(),
            "\"$1\" run claude --ignored --exact registry::capture::tests::managed_peer_fixture --nocapture --test-threads=1; exec sleep 60".into(),
            "fixture".into(), wrapper.to_str().unwrap().into(),
        ],
        cwd: fixture.home.clone(),
        home: fixture.home.clone(),
        title: None,
        isolated_environment: true,
        size: Size { cols: 80, rows: 24, cell_width: 8, cell_height: 16 },
    } }], layout: None })).unwrap().into_json().unwrap();
    let pane_id = result["pane_id"].as_str().unwrap();
    await_file(&fixture.home.join("ready.json"));
    let (automatic, has_directory) = {
        let state = registry.inner.state.lock().unwrap();
        (
            state.record.automatic.get(pane_id).cloned(),
            state.record.directories.contains_key(pane_id),
        )
    };
    assert_eq!(
        automatic
            .as_ref()
            .map(|saved| saved.conversation_id.as_str()),
        Some("native-two")
    );
    assert!(!has_directory);
    // A is a real foreground observation of native-two, queued but not written.
    registry.observe_processes();
    assert!(
        registry
            .inner
            .state
            .lock()
            .unwrap()
            .pending_directories
            .contains_key(pane_id)
    );
    // The still-running authenticated wrapper binds B through the actual socket.
    fs::write(
        fixture.home.join("rebind"),
        b"bind newer native conversation",
    )
    .unwrap();
    await_file(&fixture.home.join("rebound"));
    let expected = HarnessRecovery {
        kind: HarnessKind::Claude,
        conversation_id: "native-three".into(),
        cwd: fixture.home.join("native-cwd"),
    };
    let (recovery, automatic) = {
        let state = registry.inner.state.lock().unwrap();
        (
            state.record.recoveries.get(pane_id).cloned(),
            state.record.automatic.get(pane_id).cloned(),
        )
    };
    assert_eq!(recovery.as_ref(), Some(&expected));
    assert_eq!(automatic.as_ref(), Some(&expected));
    registry.flush_directories().unwrap();
    let durable = read_record(fixture._root.path()).unwrap().unwrap();
    assert_eq!(durable.recoveries.get(pane_id), Some(&expected));
    assert_eq!(
        durable.automatic.get(pane_id),
        Some(&expected),
        "an older queued foreground sample must not demote the newer authenticated binding"
    );
}

#[test]
fn managed_shells_receive_only_matching_bkpr_utility_without_harness_wrappers() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let executable = std::env::current_exe().unwrap();
    registry
        .configure_harnesses(&fixture.socket, &executable)
        .unwrap();
    let utilities = fixture._root.path().join("utility-bin");
    assert!(!fixture._root.path().join("harness-bin").exists());
    let mut entries = fs::read_dir(&utilities)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    entries.sort();
    assert_eq!(entries, vec![std::ffi::OsString::from("bkpr")]);
    assert_eq!(fs::read_link(utilities.join("bkpr")).unwrap(), executable);
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    registry
        .request(Request::new(Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        r#"printf '%s' "$PATH" > managed-shell-path; command -v bkpr > managed-shell-bkpr; env > managed-shell-env.tmp; mv managed-shell-env.tmp managed-shell-env; exec sleep 60"#.into(),
                    ],
                    cwd: fixture.home.clone(),
                    home: fixture.home.clone(),
                    title: None,
                    isolated_environment: true,
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                },
            }],
            layout: None,
        }))
        .unwrap();
    await_file(&fixture.home.join("managed-shell-env"));
    await_file(&fixture.home.join("managed-shell-bkpr"));
    let inherited = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let expected_path = std::env::join_paths(
        std::iter::once(utilities.clone()).chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(fixture.home.join("managed-shell-path")).unwrap(),
        expected_path.to_string_lossy()
    );
    assert_eq!(
        fs::read_to_string(fixture.home.join("managed-shell-bkpr"))
            .unwrap()
            .trim(),
        utilities.join("bkpr").to_string_lossy()
    );
    let environment = fs::read_to_string(fixture.home.join("managed-shell-env")).unwrap();
    let socket = environment
        .lines()
        .find_map(|line| line.strip_prefix("BKPR_SOCKET="))
        .expect("managed pane keeps its private session socket");
    assert_eq!(Path::new(socket), fixture.socket);
    assert!(!environment.contains("BKPR_HARNESS_WRAPPER_DIR"));
}

#[test]
fn unmanaged_launch_observation_publishes_selector_and_durable_integration_once() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    registry
        .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
        .unwrap();
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let binary_dir = fixture.home.join("recognized-claude");
    fs::create_dir_all(&binary_dir).unwrap();
    fs::set_permissions(&binary_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let binary = binary_dir.join("claude");
    fs::copy("/bin/sh", &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let alias = binary_dir.join("claude-code");
    std::os::unix::fs::symlink(&binary, &alias).unwrap();
    let spawn = |executable: &Path, reference: &str, ready: &str| {
        registry
            .request(Request::new(Operation::PaneSpawn {
                workspace_id: None,
                window_id: None,
                expected_revision: None,
                panes: vec![PaneSpawnEntry {
                    reference: reference.into(),
                    spec: PaneSpawnSpec {
                        argv: vec![
                            executable.to_str().unwrap().into(),
                            "-c".into(),
                            format!("printf ready > \"$HOME/{ready}\"; IFS= read -r hold"),
                        ],
                        cwd: fixture.home.clone(),
                        home: fixture.home.clone(),
                        title: None,
                        isolated_environment: true,
                        size: Size {
                            cols: 80,
                            rows: 24,
                            cell_width: 8,
                            cell_height: 16,
                        },
                    },
                }],
                layout: None,
            }))
            .unwrap()
            .into_json()
            .unwrap()["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let observe = |pane_id: &str, expected: Option<bool>| -> HarnessInfo {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            registry.observe_processes();
            if let Some(harness) = registry
                .snapshot()
                .unwrap()
                .panes
                .into_iter()
                .find(|pane| pane.id == pane_id)
                .and_then(|pane| pane.harness)
                && harness.integration_resolved
                && harness.durable_integration == expected
            {
                return harness;
            }
            assert!(
                Instant::now() < deadline,
                "integration observation did not complete for {pane_id}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };
    let first = spawn(&binary, "first", "first-ready");
    await_file(&fixture.home.join("first-ready"));
    let first_harness = observe(&first, Some(false));
    assert_eq!(first_harness.kind, HarnessKind::Claude);
    assert!(first_harness.managed.is_none());
    assert_eq!(first_harness.launch_selector.as_deref(), Some("claude"));
    assert_eq!(first_harness.durable_integration, Some(false));

    let alias_pane = spawn(&alias, "alias", "alias-ready");
    await_file(&fixture.home.join("alias-ready"));
    let alias_harness = observe(&alias_pane, Some(false));
    assert_eq!(alias_harness.kind, HarnessKind::Claude);
    assert_eq!(
        alias_harness.launch_selector.as_deref(),
        Some("claude-code")
    );

    let data = crate::harness::integration_data_root(&fixture.home, true);
    let manifest_path = bkpr_protocol::integration::manifest_path(&data, HarnessKind::Claude, &[]);
    let profile = manifest_path.parent().unwrap();
    fs::create_dir_all(profile).unwrap();
    for directory in profile
        .ancestors()
        .take_while(|directory| directory.starts_with(&fixture.home))
    {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let root = data.join("claude/versions/fixture");
    fs::create_dir_all(&root).unwrap();
    let manifest = serde_json::json!({
        "schema": 1,
        "kind": "claude",
        "program": "/bin/bkpr",
        "version": "test",
        "root": root,
        "assets": [],
        "entries": [],
        "files": [],
        "removals": [],
    });
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).unwrap();

    let second = spawn(&binary, "second", "second-ready");
    await_file(&fixture.home.join("second-ready"));
    let second_harness = observe(&second, Some(true));
    assert_eq!(second_harness.kind, HarnessKind::Claude);
    assert_eq!(second_harness.launch_selector.as_deref(), Some("claude"));
    assert_eq!(second_harness.durable_integration, Some(true));
    registry.observe_processes();
    let snapshot = registry.snapshot().unwrap();
    for (pane_id, selector) in [(&first, "claude"), (&alias_pane, "claude-code")] {
        let harness = snapshot
            .panes
            .iter()
            .find(|pane| &pane.id == pane_id)
            .unwrap()
            .harness
            .as_ref()
            .unwrap();
        assert_eq!(harness.durable_integration, Some(false));
        assert_eq!(harness.launch_selector.as_deref(), Some(selector));
    }
}

#[cfg(target_os = "linux")]
#[path = "channel_tests.rs"]
mod channel_tests;

#[test]
fn stalled_probe_does_not_block_later_hints_and_late_result_is_retained() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let panes = [("probe-a", 9001, "birth-a"), ("probe-b", 9002, "birth-b")];
    {
        let mut state = registry.inner.state.lock().unwrap();
        for (id, pid, birth) in panes {
            state.record.registry.panes.push(PaneInfo {
                id: id.into(),
                workspace_id: None,
                window_id: None,
                title: "shell".into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: "/work".into(),
                foreground_cwd: Some("/work".into()),
                harness: Some(HarnessInfo {
                    kind: HarnessKind::Omp,
                    pid,
                    birth: birth.into(),
                    cwd: "/work".into(),
                    managed: None,
                    launch_selector: None,
                    durable_integration: None,
                    integration_resolved: false,
                }),
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: None,
                home: fixture.home.clone(),
                isolated_environment: true,
            });
        }
    }
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(4);
    let (release_tx, release_rx) = crossbeam_channel::unbounded::<()>();
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: super::super::IntegrationProbeHook = {
        let calls = Arc::clone(&calls);
        let release_rx = Mutex::new(release_rx);
        Arc::new(move |probe: &IntegrationProbe| {
            calls.fetch_add(1, Ordering::SeqCst);
            if probe.key.birth == "birth-a" {
                entered_tx.send(probe.key.pid).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                Some(false)
            } else {
                Some(true)
            }
        })
    };
    *registry.inner.integration_probe_hook.lock().unwrap() = Some(hook);

    let a = || {
        registry.observe_launch(
            "probe-a",
            HarnessKind::Omp,
            9001,
            "birth-a",
            Some(Path::new("/work")),
            true,
        )
    };
    assert!(!a().2);
    assert_eq!(
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        9001,
        "stalled probe was not admitted to a worker"
    );
    // Repeated observations of the pending launch deduplicate probe work.
    assert!(!a().2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let b = || {
        registry.observe_launch(
            "probe-b",
            HarnessKind::Omp,
            9002,
            "birth-b",
            Some(Path::new("/work")),
            true,
        )
    };
    assert!(!b().2);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = registry.inner.integration_observations.lock().unwrap();
        if state
            .get(&IntegrationKey {
                pane_id: "probe-b".into(),
                kind: "omp",
                pid: 9002,
                birth: "birth-b".into(),
            })
            .is_some_and(|entry| !entry.pending)
        {
            break;
        }
        drop(state);
        assert!(
            Instant::now() < deadline,
            "later probe was blocked by stalled lookup"
        );
        thread::yield_now();
    }
    let (_, durable, resolved) = b();
    assert_eq!((durable, resolved), (Some(true), true));

    // A probe that exceeds its publication wait falls back to unknown, then keeps its late result.
    {
        let mut state = registry.inner.integration_observations.lock().unwrap();
        let entry = state
            .get_mut(&IntegrationKey {
                pane_id: "probe-a".into(),
                kind: "omp",
                pid: 9001,
                birth: "birth-a".into(),
            })
            .unwrap();
        entry.started_at = Instant::now()
            .checked_sub(super::super::INTEGRATION_PROBE_TIMEOUT + Duration::from_secs(1))
            .unwrap();
    }
    assert!(a().2, "stalled probe must not suppress the hint forever");
    assert_eq!(a().1, None);
    // A replacement launch in the same pane owns a separate key and verdict.
    let replacement = || {
        registry.observe_launch(
            "probe-a",
            HarnessKind::Omp,
            9003,
            "birth-a-replacement",
            Some(Path::new("/work")),
            true,
        )
    };
    assert!(!replacement().2);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = registry.inner.integration_observations.lock().unwrap();
        if state
            .get(&IntegrationKey {
                pane_id: "probe-a".into(),
                kind: "omp",
                pid: 9003,
                birth: "birth-a-replacement".into(),
            })
            .is_some_and(|entry| !entry.pending)
        {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let (_, replacement_durable, replacement_resolved) = replacement();
    assert_eq!(
        (replacement_durable, replacement_resolved),
        (Some(true), true)
    );
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = registry.inner.integration_observations.lock().unwrap();
        if state
            .get(&IntegrationKey {
                pane_id: "probe-a".into(),
                kind: "omp",
                pid: 9001,
                birth: "birth-a".into(),
            })
            .is_some_and(|entry| !entry.pending)
        {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline, "late probe result was lost");
        thread::yield_now();
    }
    let (_, durable, resolved) = a();
    assert_eq!((durable, resolved), (Some(false), true));
    let (_, durable, resolved) = replacement();
    assert_eq!(
        (durable, resolved),
        (Some(true), true),
        "retired launch result must not overwrite the replacement"
    );
}

#[test]
fn integration_probe_queue_capacity_falls_back_without_blocking_hints() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    struct Gate(Arc<(Mutex<bool>, std::sync::Condvar)>);
    impl Drop for Gate {
        fn drop(&mut self) {
            let (lock, ready) = &*self.0;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
    }
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let _gate_guard = Gate(Arc::clone(&gate));
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: super::super::IntegrationProbeHook = {
        let gate = Arc::clone(&gate);
        let calls = Arc::clone(&calls);
        Arc::new(move |_probe: &IntegrationProbe| {
            calls.fetch_add(1, Ordering::SeqCst);
            let (lock, ready) = &*gate;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = ready.wait(open).unwrap();
            }
            Some(true)
        })
    };
    let sender = super::super::start_integration_workers().unwrap();
    *registry.inner.integration_sender.lock().unwrap() = Some(sender);
    *registry.inner.integration_probe_hook.lock().unwrap() = Some(hook);
    let total = super::super::INTEGRATION_WORKERS + super::super::INTEGRATION_QUEUE + 8;
    {
        let mut state = registry.inner.state.lock().unwrap();
        for index in 0..total {
            state.record.registry.panes.push(PaneInfo {
                id: format!("queued-{index}"),
                workspace_id: None,
                window_id: None,
                title: "shell".into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: "/work".into(),
                foreground_cwd: Some("/work".into()),
                harness: None,
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: None,
                home: fixture.home.clone(),
                isolated_environment: true,
            });
        }
    }
    let mut accepted = 0;
    let mut fallback = 0;
    let mut rejected = None;
    for index in 0..total {
        let (_, _, resolved) = registry.observe_launch(
            &format!("queued-{index}"),
            HarnessKind::Claude,
            10_000 + index as u32,
            &format!("queued-birth-{index}"),
            Some(Path::new("/work")),
            true,
        );
        if resolved {
            fallback += 1;
            if rejected.is_none() {
                rejected = Some(index);
            }
        } else {
            accepted += 1;
        }
    }
    assert!(
        fallback > 0,
        "saturating the bounded probe queue must fall back to run-only hints"
    );
    assert!(accepted <= super::super::INTEGRATION_WORKERS + super::super::INTEGRATION_QUEUE);
    let (lock, ready) = &*gate;
    *lock.lock().unwrap() = true;
    ready.notify_all();
    // Release blocked workers before the temporary fixture drops.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = registry.inner.integration_observations.lock().unwrap();
        if state.values().all(|entry| !entry.pending) {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let index = rejected.expect("saturated queue must reject one probe");
    let (_, durable, resolved) = registry.observe_launch(
        &format!("queued-{index}"),
        HarnessKind::Claude,
        10_000 + index as u32,
        &format!("queued-birth-{index}"),
        Some(Path::new("/work")),
        true,
    );
    assert!(
        (durable, resolved) == (None, true),
        "a saturated fallback must stay resolved run-only instead of reverting to pending"
    );
}

#[test]
fn stalled_probe_publication_is_monotonic_and_applies_late_result() {
    use std::sync::{Arc, Mutex};
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    registry
        .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
        .unwrap();
    registry
        .inner
        .observer_started
        .store(true, Ordering::Release);
    let binary_dir = fixture.home.join("recognized-partial");
    fs::create_dir_all(&binary_dir).unwrap();
    fs::set_permissions(&binary_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let binary = binary_dir.join("claude");
    fs::copy("/bin/sh", &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::unbounded::<()>();
    let hook: super::super::IntegrationProbeHook = {
        let release_rx = Mutex::new(release_rx);
        Arc::new(move |_probe: &IntegrationProbe| {
            entered_tx.send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            Some(false)
        })
    };
    *registry.inner.integration_probe_hook.lock().unwrap() = Some(hook);
    let pane_id = registry
        .request(Request::new(Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec![
                        binary.to_str().unwrap().into(),
                        "-c".into(),
                        "printf ready > \"$HOME/partial-ready\"; IFS= read -r hold".into(),
                    ],
                    cwd: fixture.home.clone(),
                    home: fixture.home.clone(),
                    title: None,
                    isolated_environment: true,
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                },
            }],
            layout: None,
        }))
        .unwrap()
        .into_json()
        .unwrap()["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    await_file(&fixture.home.join("partial-ready"));
    let harness = |registry: &Registry| {
        registry
            .snapshot()
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.id == pane_id)
            .and_then(|pane| pane.harness)
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        registry.observe_processes();
        if harness(registry).kind == HarnessKind::Claude {
            break;
        }
        assert!(Instant::now() < deadline, "recognition was not published");
        thread::yield_now();
    }
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let pending = harness(registry);
    assert!(!pending.integration_resolved);
    let key = IntegrationKey {
        pane_id: pane_id.clone(),
        kind: "claude",
        pid: pending.pid,
        birth: pending.birth.clone(),
    };
    {
        let mut state = registry.inner.integration_observations.lock().unwrap();
        let entry = state.get_mut(&key).unwrap();
        entry.started_at = Instant::now()
            .checked_sub(super::super::INTEGRATION_PROBE_TIMEOUT + Duration::from_secs(1))
            .unwrap();
    }
    registry.observe_processes();
    let fallback = harness(registry);
    assert!(
        fallback.integration_resolved,
        "timed-out probe must publish run-only guidance"
    );
    assert_eq!(fallback.durable_integration, None);
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = registry.inner.integration_observations.lock().unwrap();
        if state.get(&key).is_some_and(|entry| !entry.pending) {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline, "late result was not stored");
        thread::yield_now();
    }
    registry.observe_processes();
    let late = harness(registry);
    assert!(late.integration_resolved);
    assert_eq!(late.durable_integration, Some(false));
    assert_eq!(late.launch_selector.as_deref(), Some("claude"));
}

#[test]
fn observation_cache_overflow_keeps_launches_resolved_run_only() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let (sender, _receiver): (
        crossbeam_channel::Sender<super::super::IntegrationTask>,
        crossbeam_channel::Receiver<super::super::IntegrationTask>,
    ) = crossbeam_channel::bounded(super::super::INTEGRATION_QUEUE);
    *registry.inner.integration_sender.lock().unwrap() = Some(sender);
    {
        let mut state = registry.inner.state.lock().unwrap();
        for id in ["overflow-old", "overflow-new"] {
            state.record.registry.panes.push(PaneInfo {
                id: id.into(),
                workspace_id: None,
                window_id: None,
                title: "shell".into(),
                status: PaneStatus::Running,
                exit_code: None,
                cwd: "/work".into(),
                foreground_cwd: Some("/work".into()),
                harness: None,
                harness_status: None,
                harness_status_changed_at_ms: None,
                project: None,
                home: fixture.home.clone(),
                isolated_environment: true,
            });
        }
    }
    {
        let mut observations = registry.inner.integration_observations.lock().unwrap();
        for index in 0..super::super::MAX_INTEGRATION_OBSERVATIONS {
            let id = if index == 0 {
                "overflow-old".to_owned()
            } else {
                format!("resident-{index}")
            };
            observations.insert(
                IntegrationKey {
                    pane_id: id.clone(),
                    kind: "omp",
                    pid: 20_000 + index as u32,
                    birth: format!("resident-birth-{index}"),
                },
                IntegrationObservation {
                    launch_selector: Some("omp".into()),
                    durable: Some(true),
                    pending: false,
                    resolved: true,
                    last_used: index as u64,
                    started_at: Instant::now(),
                },
            );
        }
    }
    let (_, durable, resolved) = registry.observe_launch(
        "overflow-new",
        HarnessKind::Omp,
        21_000,
        "overflow-new-birth",
        Some(Path::new("/work")),
        true,
    );
    assert_eq!(
        (durable, resolved),
        (None, true),
        "cache overflow must not publish a pending hint after pressure"
    );
    let overflowed_old = registry.observe_launch(
        "overflow-old",
        HarnessKind::Omp,
        20_000,
        "resident-birth-0",
        Some(Path::new("/work")),
        true,
    );
    assert_eq!(
        (overflowed_old.1, overflowed_old.2),
        (None, true),
        "an evicted live launch must stay resolved run-only when re-observed"
    );
}

#[test]
fn integration_probe_results_stay_with_their_owning_registry_after_retirement() {
    use std::sync::{Arc, Mutex};
    fn add_pane(registry: &Registry, home: &Path) {
        let mut state = registry.inner.state.lock().unwrap();
        state.record.registry.panes.push(PaneInfo {
            id: "shared-pane".into(),
            workspace_id: None,
            window_id: None,
            title: "shell".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/work".into(),
            foreground_cwd: Some("/work".into()),
            harness: None,
            harness_status: None,
            harness_status_changed_at_ms: None,
            project: None,
            home: home.to_owned(),
            isolated_environment: true,
        });
    }
    let owner_a = Fixture::new();
    let owner_b = Fixture::new();
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::unbounded::<()>();
    let hook_a: super::super::IntegrationProbeHook = {
        let release_rx = Mutex::new(release_rx);
        Arc::new(move |_probe: &IntegrationProbe| {
            entered_tx.send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            done_tx.send(()).unwrap();
            Some(false)
        })
    };
    let hook_b: super::super::IntegrationProbeHook =
        Arc::new(|_probe: &IntegrationProbe| Some(true));
    let sender_a = super::super::start_integration_workers().unwrap();
    let sender_b = super::super::start_integration_workers().unwrap();
    *owner_a.registry.inner.integration_sender.lock().unwrap() = Some(sender_a);
    *owner_b.registry.inner.integration_sender.lock().unwrap() = Some(sender_b);
    *owner_a
        .registry
        .inner
        .integration_probe_hook
        .lock()
        .unwrap() = Some(hook_a);
    *owner_b
        .registry
        .inner
        .integration_probe_hook
        .lock()
        .unwrap() = Some(hook_b);
    add_pane(&owner_a.registry, &owner_a.home);
    add_pane(&owner_b.registry, &owner_b.home);
    let probe = |registry: &Registry| {
        registry.observe_launch(
            "shared-pane",
            HarnessKind::Omp,
            22_000,
            "shared-birth",
            Some(Path::new("/work")),
            true,
        )
    };
    assert!(!probe(&owner_a.registry).2);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!probe(&owner_b.registry).2);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = owner_b
            .registry
            .inner
            .integration_observations
            .lock()
            .unwrap();
        if state.values().any(|entry| !entry.pending) {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let (_, durable, resolved) = probe(&owner_b.registry);
    assert_eq!((durable, resolved), (Some(true), true));
    drop(owner_a);
    release_tx.send(()).unwrap();
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = owner_b
            .registry
            .inner
            .integration_observations
            .lock()
            .unwrap();
        if state
            .values()
            .all(|entry| !entry.pending && entry.durable == Some(true))
        {
            break;
        }
        drop(state);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let (_, durable, resolved) = probe(&owner_b.registry);
    assert_eq!(
        (durable, resolved),
        (Some(true), true),
        "retired owner result must not overwrite another registry's verdict"
    );
}
