use super::*;

struct ResumeResize(Option<std::sync::mpsc::SyncSender<()>>);
impl Drop for ResumeResize {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.try_send(());
        }
    }
}
struct ReleaseClipboard {
    registry: Registry,
    pane_id: String,
    view_id: String,
    request_id: Option<String>,
}
impl ReleaseClipboard {
    fn release(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            let _ = pane_request(
                &self.registry,
                &self.pane_id,
                PaneRequest::Clipboard {
                    view_id: self.view_id.clone(),
                    request_id,
                    response: ClipboardResponse::denied(),
                },
            );
        }
    }
}
impl Drop for ReleaseClipboard {
    fn drop(&mut self) {
        self.release();
    }
}
fn pane_request(registry: &Registry, pane_id: &str, request: PaneRequest) -> Result<Value> {
    registry
        .request(Request::new(Operation::Pane {
            pane_id: pane_id.into(),
            request,
        }))
        .and_then(Payload::into_json)
}
fn policy_spec(cols: u16) -> ViewSpec {
    ViewSpec {
        size: size(cols),
        visible: true,
        interactive: true,
        input: false,
        clipboard: false,
        kitty_graphics: false,
    }
}
fn geometry(registry: &Registry, pane_id: &str, view_id: &str) -> (u16, u16) {
    let snapshot = poll(registry, pane_id, view_id);
    (
        snapshot.size_owner.unwrap().size.cols,
        snapshot.frame.unwrap().size.cols,
    )
}
fn wait_file(path: &Path, expected: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if fs::read(path).ok().as_deref() == Some(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "child did not produce {:?}: {:?}",
            path,
            fs::read(path)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn assert_physical_size(registry: &Registry, pane_id: &str, owner: &str, home: &Path, cols: u16) {
    // The priority resize wake is consumed before this native command acknowledgement.
    pane_request(
        registry,
        pane_id,
        PaneRequest::Focus {
            view_id: owner.into(),
            focused: true,
        },
    )
    .unwrap();
    pane_request(
        registry,
        pane_id,
        PaneRequest::Input {
            view_id: owner.into(),
            data: b"stty size > actual-size\n".to_vec(),
        },
    )
    .unwrap();
    wait_file(&home.join("actual-size"), format!("24 {cols}\n").as_bytes());
    assert_eq!(geometry(registry, pane_id, owner), (cols, cols));
}
fn spawn_shell(registry: &Registry, home: &Path, argv: Vec<String>) -> String {
    let mut launch = spec(home);
    launch.argv = argv;
    send(
        registry,
        Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: launch,
            }],
            layout: None,
        },
    )["pane_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn view_policy_acceptance_does_not_wait_for_clipboard_or_pending_native_input() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("clipboard-policy");
    let pane_id = spawn_shell(
        registry,
        &home,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            r"while [ ! -f query ]; do sleep 0.01; done; printf '\033]52;c;?\007'; exec /bin/sh"
                .into(),
        ],
    );
    let owner = view(registry, &pane_id, 80);
    let other_home = fixture.home("unrelated");
    let other = spawn_shell(registry, &other_home, vec!["/bin/sh".into()]);
    let other_owner = view(registry, &other, 80);
    fs::write(home.join("query"), b"query").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let pending = loop {
        if let Some(pending) = poll(registry, &pane_id, &owner).clipboard {
            break pending;
        }
        assert!(
            Instant::now() < deadline,
            "clipboard did not hold the native worker"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut release = ReleaseClipboard {
        registry: registry.clone(),
        pane_id: pane_id.clone(),
        view_id: owner.clone(),
        request_id: Some(pending.request_id),
    };
    let pane = registry
        .inner
        .state
        .lock()
        .unwrap()
        .live
        .get(&pane_id)
        .unwrap()
        .clone();
    let input_registry = registry.clone();
    let input_pane = pane_id.clone();
    let input_owner = owner.clone();
    let input = std::thread::spawn(move || {
        pane_request(
            &input_registry,
            &input_pane,
            PaneRequest::Input {
                view_id: input_owner,
                data: b"printf accepted > accepted-input\n".to_vec(),
            },
        )
    });
    // Scheduling barrier only: a real authorized input now waits behind the callback,
    // holding the native-command gate. Policy acceptance must not share that gate.
    let deadline = Instant::now() + Duration::from_secs(1);
    while pane.commands.is_empty() {
        assert!(
            Instant::now() < deadline,
            "input never entered the native queue"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let policy_registry = registry.clone();
    let policy_pane = pane_id.clone();
    let policy_owner = owner.clone();
    let (progress_tx, progress_rx) = std::sync::mpsc::sync_channel(1);
    let policy = std::thread::spawn(move || {
        let result = (|| -> Result<Vec<(u16, u16)>> {
            let attached = pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Attach {
                    spec: policy_spec(120),
                },
            )?;
            let temporary = attached["view_id"].as_str().unwrap().to_owned();
            let mut observed = vec![geometry(&policy_registry, &policy_pane, &policy_owner)];
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Update {
                    view_id: temporary.clone(),
                    spec: policy_spec(140),
                },
            )?;
            observed.push(geometry(&policy_registry, &policy_pane, &policy_owner));
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Pin {
                    view_id: policy_owner.clone(),
                    size: Some(size(100)),
                },
            )?;
            observed.push(geometry(&policy_registry, &policy_pane, &policy_owner));
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Update {
                    view_id: temporary.clone(),
                    spec: policy_spec(160),
                },
            )?;
            observed.push(geometry(&policy_registry, &policy_pane, &policy_owner));
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Detach { view_id: temporary },
            )?;
            observed.push(geometry(&policy_registry, &policy_pane, &policy_owner));
            Ok(observed)
        })();
        let _ = progress_tx.send(result);
    });
    // Unrelated native input must also progress before the blocked pane is released.
    pane_request(
        registry,
        &other,
        PaneRequest::Input {
            view_id: other_owner,
            data: b"printf other > progressed\n".to_vec(),
        },
    )
    .unwrap();
    wait_file(&other_home.join("progressed"), b"other");
    let progress = progress_rx.recv_timeout(Duration::from_secs(1));
    release.release();
    policy.join().unwrap();
    let accepted_input = input.join().unwrap().unwrap();
    assert_eq!(accepted_input["accepted"], true);
    let observed = progress
        .expect("view policy waited for native execution")
        .unwrap();
    assert_eq!(
        observed,
        vec![(120, 80), (140, 80), (100, 80), (100, 80), (100, 80)],
        "policy results must expose desired geometry separately from the blocked frame"
    );
    wait_file(&home.join("accepted-input"), b"accepted");
    assert_physical_size(registry, &pane_id, &owner, &home, 100);
    assert_eq!(poll(registry, &pane_id, &owner).views.len(), 1);
}

#[test]
fn policy_acceptance_during_in_flight_resize_converges_to_latest_authority() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("in-flight-policy");
    let pane_id = spawn_shell(registry, &home, vec!["/bin/sh".into()]);
    let owner = view(registry, &pane_id, 80);
    let pane = registry
        .inner
        .state
        .lock()
        .unwrap()
        .live
        .get(&pane_id)
        .unwrap()
        .clone();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *pane.shared.resize_barrier.lock().unwrap() = Some(Arc::new(crate::ResizeBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let release = ResumeResize(Some(resume));
    let attaching_registry = registry.clone();
    let attaching_pane = pane_id.clone();
    let (attached_tx, attached_rx) = std::sync::mpsc::sync_channel(1);
    let attaching = std::thread::spawn(move || {
        let _ = attached_tx.send(pane_request(
            &attaching_registry,
            &attaching_pane,
            PaneRequest::Attach {
                spec: policy_spec(120),
            },
        ));
    });
    let captured = entered_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("native resize did not enter controlled boundary");
    assert_eq!(captured.cols, 120);
    let admission = attached_rx.recv_timeout(Duration::from_secs(1));
    if admission.is_err() {
        drop(release);
        attaching.join().unwrap();
        panic!("Attach waited for native resize instead of returning policy acceptance");
    }
    let admitted = admission.unwrap().unwrap();
    attaching.join().unwrap();
    let temporary = admitted["view_id"].as_str().unwrap().to_owned();
    let policy_registry = registry.clone();
    let policy_pane = pane_id.clone();
    let policy_owner = owner.clone();
    let (progress_tx, progress_rx) = std::sync::mpsc::sync_channel(1);
    let policy = std::thread::spawn(move || {
        let result = (|| -> Result<(u16, u16)> {
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Update {
                    view_id: temporary.clone(),
                    spec: policy_spec(150),
                },
            )?;
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Pin {
                    view_id: policy_owner.clone(),
                    size: Some(size(90)),
                },
            )?;
            pane_request(
                &policy_registry,
                &policy_pane,
                PaneRequest::Detach { view_id: temporary },
            )?;
            Ok(geometry(&policy_registry, &policy_pane, &policy_owner))
        })();
        let _ = progress_tx.send(result);
    });
    let progress = progress_rx.recv_timeout(Duration::from_secs(1));
    // The native operation applies its already-captured120, then the pending coalesced
    // wake must reconcile latest90 before the following FIFO control acknowledgement.
    drop(release);
    policy.join().unwrap();
    assert_eq!(
        progress
            .expect("policy update waited for in-flight native resize")
            .unwrap(),
        (90, 80)
    );
    assert_physical_size(registry, &pane_id, &owner, &home, 90);
    assert_eq!(poll(registry, &pane_id, &owner).views.len(), 1);
}

fn colors(
    view_id: String,
    palette: Option<Vec<[u8; 3]>>,
    ansi: Option<[[u8; 3]; 16]>,
    observed_ansi: Option<[[u8; 3]; 16]>,
) -> PaneRequest {
    PaneRequest::Colors {
        view_id,
        foreground: Some([230; 3]),
        background: Some([12; 3]),
        cursor: None,
        palette,
        ansi,
        observed_ansi,
    }
}

#[test]
fn colors_keep_one_owners_observed_base_across_incomplete_probes() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("observed-palette");
    let pane_id = spawn_shell(registry, &home, vec!["/bin/sh".into()]);
    let owner = view(registry, &pane_id, 80);
    let palette = |view_id: &str| poll(registry, &pane_id, view_id).frame.unwrap().palette;
    let factory = palette(&owner);
    let first_observed = [[101, 102, 103]; 16];
    let next_observed = [[111, 112, 113]; 16];
    let full = vec![[121, 122, 123]; 256];
    let preset = [[51, 52, 53]; 16];
    let apply = |view_id: &str, palette, ansi, observed_ansi| {
        pane_request(
            registry,
            &pane_id,
            colors(view_id.into(), palette, ansi, observed_ansi),
        )
        .unwrap();
    };

    apply(&owner, None, Some(preset), Some(first_observed));
    assert_eq!(palette(&owner)[..16], preset);
    apply(&owner, None, None, None);
    assert_eq!(palette(&owner)[..16], first_observed);
    assert_eq!(palette(&owner)[16..], factory[16..]);

    apply(&owner, Some(full.clone()), None, None);
    assert_eq!(palette(&owner), full);
    apply(&owner, None, Some(preset), Some(next_observed));
    assert_eq!(palette(&owner)[..16], preset);
    apply(&owner, None, None, None);
    let effective = palette(&owner);
    assert_eq!(effective[..16], next_observed);
    assert_eq!(effective[16..], full[16..]);

    let replacement = view(registry, &pane_id, 80);
    apply(&replacement, None, Some(preset), None);
    assert_eq!(palette(&replacement)[16..], factory[16..]);
    apply(&replacement, None, None, None);
    assert_eq!(palette(&replacement), factory);
}

#[test]
fn snapshots_follow_detectable_application_color_overrides() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("application-colors");
    let script = r#"read -r line
printf '\033]4;1;rgb:12/34/56\007\033]10;rgb:01/02/03\007\033]11;rgb:10/20/30\007'
read -r line
printf '\033]104;1\007\033]110\007\033]111\007'
read -r line"#;
    let pane_id = spawn_shell(
        registry,
        &home,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
    );
    let owner = pane_request(
        registry,
        &pane_id,
        PaneRequest::Attach {
            spec: ViewSpec {
                input: true,
                ..policy_spec(80)
            },
        },
    )
    .unwrap()["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let preset = [[51, 52, 53]; 16];
    pane_request(
        registry,
        &pane_id,
        colors(owner.clone(), None, Some(preset), None),
    )
    .unwrap();
    let snapshot = || poll(registry, &pane_id, &owner);
    let defaults = bkpr_protocol::PaneColorOverrides::default();
    let before = snapshot();
    assert_eq!(before.color_overrides, Some(defaults));
    pane_request(
        registry,
        &pane_id,
        colors(owner.clone(), None, Some(preset), None),
    )
    .unwrap();
    assert_eq!(snapshot().revision, before.revision);
    let advance = |expected| {
        pane_request(
            registry,
            &pane_id,
            PaneRequest::Input {
                view_id: owner.clone(),
                data: b"next\n".to_vec(),
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = snapshot();
            if snapshot.color_overrides == Some(expected) {
                break snapshot.frame.unwrap();
            }
            assert!(Instant::now() < deadline, "{:?}", snapshot.color_overrides);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let application = bkpr_protocol::PaneColorOverrides {
        foreground: true,
        background: true,
        ansi_mask: 1 << 1,
    };
    let frame = advance(application);
    assert_eq!(frame.foreground, [1, 2, 3]);
    assert_eq!(frame.background, [16, 32, 48]);
    assert_eq!(frame.palette[1], [18, 52, 86]);

    pane_request(
        registry,
        &pane_id,
        PaneRequest::Colors {
            view_id: owner.clone(),
            foreground: None,
            background: None,
            cursor: None,
            palette: None,
            ansi: None,
            observed_ansi: None,
        },
    )
    .unwrap();
    let clearing = snapshot();
    assert_eq!(clearing.color_overrides, Some(application));
    let frame = clearing.frame.unwrap();
    assert_eq!(frame.foreground, [1, 2, 3]);
    assert_eq!(frame.background, [16, 32, 48]);
    assert_eq!(frame.palette[1], [18, 52, 86]);
    assert_eq!(
        advance(defaults).palette[1],
        bkpr_terminal_engine::Terminal::factory_palette()[1]
    );
}

#[test]
fn passive_visible_views_see_unseeded_defaults_without_application_overrides() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("passive-colors");
    let pane_id = spawn_shell(registry, &home, vec!["/bin/sh".into()]);
    let passive = view(registry, &pane_id, 80);
    let policy = |spec| {
        pane_request(
            registry,
            &pane_id,
            PaneRequest::Update {
                view_id: passive.clone(),
                spec,
            },
        )
        .unwrap();
    };
    policy(ViewSpec {
        visible: false,
        interactive: false,
        ..policy_spec(80)
    });
    policy(policy_spec(80));
    let snapshot = poll(registry, &pane_id, &passive);
    assert!(snapshot.size_owner.is_none());
    assert!(
        pane_request(
            registry,
            &pane_id,
            colors(passive.clone(), None, None, None)
        )
        .is_err()
    );
    assert_eq!(snapshot.color_overrides, Some(Default::default()));
    assert_eq!(snapshot.frame.unwrap().background, [0; 3]);
}

#[test]
fn queued_colors_cannot_apply_after_the_exact_size_owner_changes() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("queued-colors");
    let pane_id = spawn_shell(registry, &home, vec!["/bin/sh".into()]);
    let owner = view(registry, &pane_id, 80);
    let factory = poll(registry, &pane_id, &owner).frame.unwrap().palette;
    let pane = registry.inner.state.lock().unwrap().live[&pane_id].clone();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *pane.shared.resize_barrier.lock().unwrap() = Some(Arc::new(crate::ResizeBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let release = ResumeResize(Some(resume));
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Update {
            view_id: owner.clone(),
            spec: policy_spec(120),
        },
    )
    .unwrap();
    assert_eq!(
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .cols,
        120
    );

    let ansi = [[77, 88, 99]; 16];
    let request = colors(owner.clone(), None, Some(ansi), None);
    let queued_registry = registry.clone();
    let queued_pane = pane_id.clone();
    let queued = std::thread::spawn(move || pane_request(&queued_registry, &queued_pane, request));
    let deadline = Instant::now() + Duration::from_secs(3);
    while pane.commands.is_empty() {
        assert!(
            Instant::now() < deadline,
            "Colors did not enter the worker FIFO"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let replacement = view(registry, &pane_id, 90);
    drop(release);
    assert!(
        queued
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("only current size owner")
    );
    assert!(pane_request(registry, &pane_id, colors(owner, None, Some(ansi), None)).is_err());
    assert_eq!(
        poll(registry, &pane_id, &replacement)
            .frame
            .unwrap()
            .palette,
        factory
    );
}

#[test]
fn enhanced_paste_never_combines_permissions_from_different_policy_versions() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("compound-grant");
    let pane_id = spawn_shell(registry, &home, vec!["/bin/sh".into()]);
    let mut input_only = policy_spec(80);
    input_only.input = true;
    let view_id = pane_request(
        registry,
        &pane_id,
        PaneRequest::Attach {
            spec: input_only.clone(),
        },
    )
    .unwrap()["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut clipboard_only = policy_spec(80);
    clipboard_only.clipboard = true;
    let start = Arc::new(std::sync::Barrier::new(2));
    let changing_registry = registry.clone();
    let changing_pane = pane_id.clone();
    let changing_view = view_id.clone();
    let changing_start = start.clone();
    let changing = std::thread::spawn(move || {
        changing_start.wait();
        for _ in 0..2000 {
            pane_request(
                &changing_registry,
                &changing_pane,
                PaneRequest::Update {
                    view_id: changing_view.clone(),
                    spec: clipboard_only.clone(),
                },
            )
            .unwrap();
            std::thread::yield_now();
            pane_request(
                &changing_registry,
                &changing_pane,
                PaneRequest::Update {
                    view_id: changing_view.clone(),
                    spec: input_only.clone(),
                },
            )
            .unwrap();
            std::thread::yield_now();
        }
    });
    start.wait();
    let mut accepted = 0;
    for _ in 0..1000 {
        let result = pane_request(
            registry,
            &pane_id,
            PaneRequest::PasteContents {
                view_id: view_id.clone(),
                location: ClipboardLocation::Standard,
                allow_unsafe: false,
                contents: vec![ClipboardContent {
                    mime: "text/plain".into(),
                    data: b"printf forbidden > forbidden\n".to_vec(),
                }],
            },
        );
        if result.is_ok() {
            accepted += 1;
        }
        std::thread::yield_now();
    }
    changing.join().unwrap();
    // Full authority is granted only after all adversarial paste attempts ended.
    let mut complete = policy_spec(80);
    complete.input = true;
    complete.clipboard = true;
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Update {
            view_id: view_id.clone(),
            spec: complete,
        },
    )
    .unwrap();
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Input {
            view_id,
            data: b"printf done > done\n".to_vec(),
        },
    )
    .unwrap();
    wait_file(&home.join("done"), b"done");
    assert_eq!(
        accepted, 0,
        "paste accepted although no complete grant ever existed"
    );
    assert!(
        !home.join("forbidden").exists(),
        "an unauthorized paste reached the actual shell"
    );
}

fn history_text(frame: &bkpr_protocol::Frame) -> String {
    frame
        .rows
        .iter()
        .map(|row| {
            row.cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn wait_history_frame(
    registry: &Registry,
    pane_id: &str,
    view_id: &str,
    ready: impl Fn(&bkpr_protocol::Frame) -> bool,
) -> bkpr_protocol::Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = poll(registry, pane_id, view_id).frame
            && ready(&frame)
        {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "history frame never became ready"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn terminal_focus_out_from_a_displaced_view_does_not_blur_the_current_view() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("focus-transfer");
    let pane = spawn_shell(
        registry,
        &home,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            r"stty raw -echo; printf '\033[?1004hfocus-ready'; exec head -c 10 > focus-events"
                .into(),
        ],
    );
    let first = view(registry, &pane, 80);
    let second = view(registry, &pane, 60);
    wait_history_frame(registry, &pane, &first, |frame| {
        history_text(frame).contains("focus-ready")
    });
    let focus = |view_id: &str, focused| {
        pane_request(
            registry,
            &pane,
            PaneRequest::Focus {
                view_id: view_id.into(),
                focused,
            },
        )
        .unwrap()
    };
    focus(&first, true);
    focus(&second, true);
    focus(&first, false);
    focus(&second, false);
    pane_request(
        registry,
        &pane,
        PaneRequest::Input {
            view_id: second,
            data: b"!".to_vec(),
        },
    )
    .unwrap();
    wait_file(&home.join("focus-events"), b"\x1b[I\x1b[I\x1b[O!");
}

#[test]
fn native_history_is_per_view_read_only_anchored_and_clamped() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("history");
    let pane_id = spawn_shell(
        registry,
        &home,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "i=0; while [ \"$i\" -lt 80 ]; do printf 'ROW-%04d\\n' \"$i\"; i=$((i+1)); done; printf 'LIVE-READY\\n'; while [ ! -f more ]; do sleep 0.01; done; while [ \"$i\" -lt 120 ]; do printf 'ROW-%04d\\n' \"$i\"; i=$((i+1)); done; printf 'LIVE-UPDATED\\n'; exec sleep 60".into(),
        ],
    );
    let owner = view(registry, &pane_id, 80);
    let reader = pane_request(
        registry,
        &pane_id,
        PaneRequest::Attach {
            spec: policy_spec(80),
        },
    )
    .unwrap()["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_history_frame(registry, &pane_id, &owner, |frame| {
        history_text(frame).contains("LIVE-READY")
    });
    assert!(
        pane_request(
            registry,
            &pane_id,
            PaneRequest::Input {
                view_id: reader.clone(),
                data: b"forbidden".to_vec(),
            },
        )
        .is_err()
    );
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: reader.clone(),
            delta: 30,
        },
    )
    .unwrap();
    let before = poll(registry, &pane_id, &reader).frame.unwrap();
    assert_eq!(before.scrollback_offset, 30);
    assert!(!before.cursor.visible);
    assert_eq!(
        poll(registry, &pane_id, &owner)
            .frame
            .unwrap()
            .scrollback_offset,
        0
    );
    fs::write(home.join("more"), b"more").unwrap();
    wait_history_frame(registry, &pane_id, &owner, |frame| {
        history_text(frame).contains("LIVE-UPDATED")
    });
    let after = poll(registry, &pane_id, &reader).frame.unwrap();
    assert_eq!(history_text(&after), history_text(&before));
    assert!(after.scrollback_offset > before.scrollback_offset);
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: reader.clone(),
            delta: i64::MAX,
        },
    )
    .unwrap();
    let oldest = poll(registry, &pane_id, &reader).frame.unwrap();
    assert_eq!(
        oldest.scrollback_offset,
        oldest.scrollback_total - u64::from(oldest.size.rows)
    );
    assert!(history_text(&oldest).contains("ROW-0000"));
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: reader.clone(),
            delta: i64::MIN,
        },
    )
    .unwrap();
    let live = poll(registry, &pane_id, &reader).frame.unwrap();
    assert_eq!(live.scrollback_offset, 0);
    assert!(history_text(&live).contains("LIVE-UPDATED"));
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: reader.clone(),
            delta: 10,
        },
    )
    .unwrap();
    pane_request(registry, &pane_id, PaneRequest::Detach { view_id: reader }).unwrap();
    let replacement = view(registry, &pane_id, 80);
    assert_eq!(
        poll(registry, &pane_id, &replacement)
            .frame
            .unwrap()
            .scrollback_offset,
        0
    );
}

#[test]
fn alternate_screen_rejects_primary_history_and_reports_native_mouse_tracking() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("alternate-history");
    let pane_id = spawn_shell(
        registry,
        &home,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "i=0; while [ \"$i\" -lt 60 ]; do printf 'PRIMARY-%04d\\n' \"$i\"; i=$((i+1)); done; printf 'PRIMARY-READY\\n'; while [ ! -f alternate ]; do sleep 0.01; done; printf '\\033[?1049h\\033[?1000h\\033[?1006hALTERNATE-READY'; while [ ! -f primary ]; do sleep 0.01; done; printf '\\033[?1000l\\033[?1049lRETURNED'; exec sleep 60".into(),
        ],
    );
    let owner = view(registry, &pane_id, 80);
    wait_history_frame(registry, &pane_id, &owner, |frame| {
        history_text(frame).contains("PRIMARY-READY")
    });
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: owner.clone(),
            delta: 20,
        },
    )
    .unwrap();
    fs::write(home.join("alternate"), b"alternate").unwrap();
    let alternate = wait_history_frame(registry, &pane_id, &owner, |frame| {
        frame.alternate_screen && history_text(frame).contains("ALTERNATE-READY")
    });
    assert!(alternate.mouse_reporting);
    assert_eq!(alternate.scrollback_offset, 0);
    assert!(
        pane_request(
            registry,
            &pane_id,
            PaneRequest::Scroll {
                view_id: owner.clone(),
                delta: i64::MAX,
            },
        )
        .unwrap_err()
        .to_string()
        .contains("alternate screen")
    );
    pane_request(
        registry,
        &pane_id,
        PaneRequest::Scroll {
            view_id: owner.clone(),
            delta: i64::MIN,
        },
    )
    .unwrap();
    assert!(!history_text(&poll(registry, &pane_id, &owner).frame.unwrap()).contains("PRIMARY"));
    fs::write(home.join("primary"), b"primary").unwrap();
    let primary = wait_history_frame(registry, &pane_id, &owner, |frame| {
        !frame.alternate_screen && history_text(frame).contains("RETURNED")
    });
    assert!(!primary.mouse_reporting);
    assert_eq!(primary.scrollback_offset, 0);
}
