#[test]
fn initial_snapshot_shutdown_and_rollback_failures_keep_separate_provenance() {
    use bkpr_protocol::{RequestFailure, RequestOutcome, Response};
    use std::{os::unix::net::UnixListener, thread, time::Duration};
    for (malformed_snapshot, cleanup_outcome, clean) in [
        (false, Some(RequestOutcome::NotDispatched), true),
        (true, Some(RequestOutcome::NotDispatched), false),
        (false, None, false),
        (false, Some(RequestOutcome::Unknown), false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("attach.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            for step in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request = transport::test_wire::read_request(&mut stream).unwrap();
                assert!(matches!(
                    (step, request.operation),
                    (
                        0,
                        Operation::Pane {
                            request: PaneRequest::Attach { .. },
                            ..
                        }
                    ) | (
                        1,
                        Operation::Pane {
                            request: PaneRequest::Poll { .. },
                            ..
                        }
                    ) | (
                        2,
                        Operation::Pane {
                            request: PaneRequest::Detach { .. },
                            ..
                        }
                    )
                ));
                let reply = match step {
                    0 => Response {
                        version: PROTOCOL_VERSION,
                        ok: true,
                        result: Some(serde_json::json!({"view_id":"admitted-view"}).into()),
                        error: None,
                        failure: None,
                    },
                    1 if malformed_snapshot => Response {
                        version: PROTOCOL_VERSION,
                        ok: true,
                        result: Some(bkpr_protocol::Payload::Pane(bkpr_protocol::PanePayload {
                            metadata: serde_json::json!({"invalid_snapshot":true}),
                            scene: None,
                        })),
                        error: None,
                        failure: None,
                    },
                    _ => Response {
                        version: PROTOCOL_VERSION,
                        ok: false,
                        result: None,
                        error: Some("operation could not complete".into()),
                        failure: if step == 1 {
                            Some(RequestFailure::SessionClosing {
                                outcome: RequestOutcome::Unknown,
                            })
                        } else {
                            cleanup_outcome
                                .map(|outcome| RequestFailure::SessionClosing { outcome })
                        },
                    },
                };
                transport::test_wire::write_response(&mut stream, &reply).unwrap();
            }
        });
        let (mut app, _received) = fixture();
        attach_fixture(&mut app);
        let spec = app.views["focused-pane"].spec.clone();
        let endpoint = Endpoint::unmanaged(&path);
        let error = attach(&endpoint, "pane", spec, false).err().unwrap();
        assert_eq!(transport::expected_shutdown(&error, true), clean);
        assert_eq!(transport::outcome_unknown(&error), !malformed_snapshot);
        server.join().unwrap();
    }
}

pub(super) fn remote_test_client() -> (
    crate::transport::client_lifetime::RegisteredClient,
    Endpoint,
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
) {
    use crate::transport::client_lifetime::{ConnectionPurpose, Connector};
    use std::{
        os::unix::net::UnixStream,
        sync::{Arc, Mutex},
        thread,
    };
    struct NativeStreams(Mutex<VecDeque<UnixStream>>);
    impl Connector for NativeStreams {
        fn remote(&self) -> bool {
            true
        }
        fn connect(&self, _: ConnectionPurpose) -> Result<UnixStream> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .context("unexpected extra request")
        }
        fn connect_async<'a>(
            &'a self,
            purpose: ConnectionPurpose,
            cancellation: &'a tokio_util::sync::CancellationToken,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<UnixStream>> + Send + 'a>> {
            Box::pin(async move {
                anyhow::ensure!(!cancellation.is_cancelled(), "native connection cancelled");
                self.connect(purpose)
            })
        }
    }
    let (lifetime, mut registration) = UnixStream::pair().unwrap();
    let (control, backend) = UnixStream::pair().unwrap();
    let identity = SessionInfo {
        name: "remote".into(),
        session_id: "remote-session".into(),
        daemon_id: "remote-daemon".into(),
        session_instance_id: "remote-session-instance".into(),
    };
    let expected = identity.clone();
    let registered = thread::spawn(move || {
        assert!(matches!(
            transport::test_wire::read_request(&mut registration)
                .unwrap()
                .operation,
            Operation::ClientRegister { .. }
        ));
        transport::test_wire::write_response(&mut registration, &Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(serde_json::json!({
                "session": expected,
                "client": {"client_id": "selected-remote-client", "token": "test-only-token"},
            }).into()),
            error: None,
            failure: None,
        }).unwrap();
        registration
    });
    let client = RegisteredClient::register_connector(
        Arc::new(NativeStreams(Mutex::new(VecDeque::from([
            lifetime, control,
        ])))),
        identity,
        None,
    )
    .unwrap();
    backend
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let lifetime = registered.join().unwrap();
    let endpoint = client.endpoint().clone();
    (client, endpoint, backend, lifetime)
}

#[test]
fn spawn_inherits_focused_foreground_directory_locally_and_remotely() {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread;

    fn spawn_fixture() -> App {
        let (mut app, _received) = fixture();
        unavailable_fixture(&mut app);
        let mut focused = app.registry.panes.remove(0);
        let mut neighbor = focused.clone();
        neighbor.id = "neighbor".into();
        neighbor.title = "neighbor shell".into();
        neighbor.cwd = "/neighbor/cwd".into();
        neighbor.foreground_cwd = Some("/neighbor/observed/cwd".into());
        neighbor.home = "/neighbor/home".into();
        neighbor.isolated_environment = true;
        neighbor.status = PaneStatus::Running;
        neighbor.workspace_id = Some("history".into());
        neighbor.window_id = Some("history-window".into());
        app.registry.panes.push(neighbor);
        focused.cwd = "/recorded/cwd".into();
        focused.foreground_cwd = None;
        focused.home = "/pane/home".into();
        focused.isolated_environment = false;
        focused.status = PaneStatus::Running;
        focused.workspace_id = Some("history".into());
        focused.window_id = Some("history-window".into());
        app.registry.panes.push(focused);
        app.registry.workspaces[0].windows[0].layout = Some(split_leaf(
            Some(LayoutNode::Leaf {
                pane_id: "neighbor".into(),
            }),
            "neighbor",
            LayoutNode::Leaf {
                pane_id: "focused-pane".into(),
            },
            Axis::Horizontal,
        ));
        let defaults = app.spawn_defaults.as_mut().unwrap();
        defaults.argv = vec!["/client/shell".into(), "--client-flag".into()];
        defaults.cwd = "/client/cwd".into();
        defaults.home = "/client/home".into();
        defaults.isolated_environment = true;
        app.state = Controller::new(&app.registry);
        app.state.focus("focused-pane".into());
        app
    }

    fn configure(app: &mut App, focused: bool, foreground: Option<&str>) {
        let pane = app
            .registry
            .panes
            .iter_mut()
            .find(|pane| pane.id == "focused-pane")
            .unwrap();
        pane.foreground_cwd = foreground.map(Into::into);
        if !focused {
            app.state.focused = None;
            app.registry.workspaces[0].windows[0].layout = None;
        }
    }

    fn rejection() -> Response {
        Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("fixture rejected spawn".into()),
            failure: None,
        }
    }

    fn local_spawn_spec(configure_app: impl FnOnce(&mut App)) -> PaneSpawnSpec {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("spawn.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (done, finished) = mpsc::channel();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let request = transport::test_wire::read_request(&mut stream).unwrap();
                        transport::test_wire::write_response(&mut stream, &rejection()).unwrap();
                        return Some(request.operation);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        match finished.try_recv() {
                            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => return None,
                            Err(mpsc::TryRecvError::Empty) => {}
                        }
                        assert!(
                            Instant::now() < deadline,
                            "spawn request was not dispatched"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accepting spawn request: {error}"),
                }
            }
        });
        let mut app = spawn_fixture();
        configure_app(&mut app);
        app.socket = Endpoint::unmanaged(&socket);
        app.spawn(size(), Axis::Horizontal).unwrap();
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        let completions = jobs.finish().unwrap();
        assert_eq!(completions.len(), 1);
        assert!(completions[0].result.is_err());
        let _ = done.send(());
        let operation = server
            .join()
            .unwrap()
            .expect("spawn request was omitted before dispatch");
        match operation {
            Operation::PaneSpawn { panes, .. } => panes.into_iter().next().unwrap().spec,
            other => panic!("unexpected spawn operation: {other:?}"),
        }
    }

    let cases = [
        (
            true,
            Some("/observed/cwd"),
            "/observed/cwd",
            "/pane/home",
            false,
        ),
        (true, None, "/recorded/cwd", "/pane/home", false),
        (false, None, "/client/cwd", "/client/home", true),
    ];
    for (focused, foreground, expected_cwd, expected_home, expected_isolated) in cases {
        let spec = local_spawn_spec(|app| configure(app, focused, foreground));
        assert_eq!(spec.cwd, PathBuf::from(expected_cwd));
        assert_eq!(spec.home, PathBuf::from(expected_home));
        assert_eq!(spec.isolated_environment, expected_isolated);
        assert_eq!(spec.argv, vec!["/client/shell", "--client-flag"]);
        assert_eq!(spec.title, None);
        assert_eq!(spec.size, size());
    }

    for (focused, foreground, expected_cwd, expected_home, expected_isolated) in cases {
        let (_client, endpoint, mut backend, _lifetime) = remote_test_client();
        let mut app = spawn_fixture();
        configure(&mut app, focused, foreground);
        app.socket = endpoint;
        let server = thread::spawn(move || {
            let Ok(request) = transport::test_wire::read_request(&mut backend) else {
                return None;
            };
            transport::test_wire::write_response(&mut backend, &rejection()).unwrap();
            Some(request.operation)
        });
        app.spawn(size(), Axis::Vertical).unwrap();
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        assert!(jobs.finish().unwrap()[0].result.is_err());
        let operation = server
            .join()
            .unwrap()
            .expect("spawn request was omitted before dispatch");
        let Operation::Client { request, .. } = operation else {
            panic!("spawn lost selected remote client authority");
        };
        let Operation::PaneSpawn { panes, .. } = *request else {
            panic!("remote spawn did not dispatch pane creation");
        };
        let spec = panes.into_iter().next().unwrap().spec;
        assert_eq!(spec.cwd, PathBuf::from(expected_cwd));
        assert_eq!(spec.home, PathBuf::from(expected_home));
        assert_eq!(spec.isolated_environment, expected_isolated);
        assert_eq!(spec.argv, vec!["/client/shell", "--client-flag"]);
        assert_eq!(spec.title, None);
        assert_eq!(spec.size, size());
    }
}

#[test]
fn remote_window_creation_keeps_remote_paths_and_backend_shell_on_the_selected_endpoint() {
    use std::thread;
    let (_client, endpoint, mut backend, _lifetime) = remote_test_client();
    let server = thread::spawn(move || {
        let request = transport::test_wire::read_request(&mut backend).unwrap();
        transport::test_wire::write_response(
            &mut backend,
            &Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some("remote fixture rejects creation without mutating registry".into()),
                failure: None,
            },
        )
        .unwrap();
        request.operation
    });
    let (mut app, _input) = fixture();
    unavailable_fixture(&mut app);
    app.socket = endpoint.clone();
    app.spawn_defaults.as_mut().unwrap().argv =
        vec!["/remote/backend-shell".into(), "--interactive".into()];
    app.spawn_defaults.as_mut().unwrap().home = "/remote/default-home".into();
    app.spawn_defaults.as_mut().unwrap().isolated_environment = false;
    app.registry.panes[0].foreground_cwd = Some("/remote-only/foreground/cwd".into());
    app.registry.panes[0].home = "/remote-only/pane/home".into();
    app.registry.panes[0].isolated_environment = true;
    app.open_form(FormKind::CreateWindow, String::new())
        .unwrap();
    assert_eq!(
        app.state.form.as_ref().unwrap().fields.directory(),
        PathBuf::from("/remote-only/foreground/cwd")
    );
    app.apply_form(size()).unwrap();
    let Operation::Client { authority, request } = server.join().unwrap() else {
        panic!("creation lost selected remote client authority");
    };
    assert_eq!(authority.client_id, "selected-remote-client");
    let Operation::WindowCreate { spec, .. } = *request else {
        panic!("window creation was not routed to the selected backend");
    };
    assert_eq!(spec.argv, app.defaults().unwrap().argv);
    assert_eq!(spec.cwd, PathBuf::from("/remote-only/foreground/cwd"));
    assert_eq!(spec.home, PathBuf::from("/remote-only/pane/home"));
    assert!(spec.isolated_environment);
    let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
    let completion = jobs.finish().unwrap();
    assert_eq!(completion.len(), 1);
    assert!(completion[0].result.is_err());
}
#[test]
fn remote_creation_disables_local_completion_and_never_starts_a_local_scan() {
    let (_client, endpoint, _control, _lifetime) = remote_test_client();
    let (mut app, _input) = fixture();
    unavailable_fixture(&mut app);
    app.socket = endpoint;
    app.open_form(FormKind::CreateWorkspace, String::new())
        .unwrap();
    let form = app.state.form.as_ref().unwrap();
    assert!(form.fields.directory_active());
    assert_eq!(form.fields.directory(), PathBuf::from("/fixture"));
    let status = form.fields.completion_status().unwrap();
    assert!(status.contains("remote"), "{status}");
    let local = app.modal_geometry(size()).1.size(size());
    assert!(crate::modal_form::completion_rect(form, local).is_none());
    assert!(
        app.path_completion.is_none(),
        "remote owner must not start a client-local completion scan"
    );
    let dialog = form.fields.dialog("Create workspace", true, None, false);
    let layout = dialog.layout(local);
    let mut surface = UiSurface::new(local);
    let mut place = |_: &mut Frame,
                     _: bkpr_tui_framework::Rect,
                     _: bkpr_tui_framework::dialog::Face| false;
    dialog.paint(
        &mut surface,
        &Theme::default(),
        &layout,
        None,
        &mut place,
    );
    let painted: String = surface
        .frame
        .rows
        .iter()
        .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
        .collect();
    assert!(
        painted.contains("Path completion unavailable on remote sessions"),
        "{painted}"
    );
    app.cancel_modal();
}
