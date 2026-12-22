use super::*;
use bkpr_protocol::{
    Axis, GraphicalAttachSpec, GraphicalPaneInfo, GraphicalPlacement, GraphicalSplit,
    SessionEndpoint, Window, Workspace, control::InspectQuery, wire,
};
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
};

fn graphical_request(socket: &Path, operation: Operation) -> Response {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut codec = wire::Codec::new().with_graphical_panes();
    let bytes = codec.encode_request(&Request::new(operation)).unwrap();
    wire::write_frame(&mut stream, wire::Kind::Request, bytes).unwrap();
    read_response(&mut stream).unwrap()
}

fn graphical_send(socket: &Path, operation: Operation) -> serde_json::Value {
    let response = graphical_request(socket, operation);
    assert!(
        response.ok,
        "graphical request rejected: {:?}",
        response.error
    );
    response.result.unwrap().into_json().unwrap()
}

fn registry(value: serde_json::Value) -> RegistrySnapshot {
    serde_json::from_value::<RegistryResult>(value)
        .unwrap()
        .registry
}

fn attach_spec(
    endpoint: &SessionEndpoint,
    state: &RegistrySnapshot,
    socket: &Path,
) -> GraphicalAttachSpec {
    let workspace = &state.workspaces[0];
    let first_leaf = |mut node: &LayoutNode| {
        while let LayoutNode::Split { first, .. } = node {
            node = first;
        }
        node.pane_id().unwrap().to_owned()
    };
    let window = &workspace.windows[0];
    GraphicalAttachSpec {
        placement: GraphicalPlacement {
            session_instance_id: endpoint.session.session_instance_id.clone(),
            workspace_id: workspace.id.clone(),
            window_id: window.id.clone(),
            expected_revision: window.revision,
            new_window: false,
            split: window.layout.as_ref().map(|layout| GraphicalSplit {
                pane_id: first_leaf(layout),
                axis: Axis::Horizontal,
                ratio: 375,
            }),
        },
        title: "External display".into(),
        socket: socket.into(),
    }
}

fn layout_update(workspace: &Workspace, window: &Window, layout: Option<LayoutNode>) -> Operation {
    Operation::LayoutUpdate {
        workspace_id: workspace.id.clone(),
        window_id: window.id.clone(),
        expected_revision: window.revision,
        layout,
    }
}

fn private_source(fixture: &Fixture) -> (PathBuf, UnixListener) {
    let path = fixture._root.path().join("external.sock");
    let source = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    source.set_nonblocking(true).unwrap();
    (path, source)
}

fn check_source(path: &Path, source: &UnixListener) {
    let mut viewer = UnixStream::connect(path).unwrap();
    viewer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (mut peer, _) = source.accept().unwrap();
    peer.write_all(b"RFB 003.008\n").unwrap();
    let mut greeting = [0; 12];
    viewer.read_exact(&mut greeting).unwrap();
    assert_eq!(&greeting, b"RFB 003.008\n");
}

fn durable_registry(fixture: &Fixture, endpoint: &SessionEndpoint) -> serde_json::Value {
    let path = fixture
        .state
        .join("sessions")
        .join(bkpr_protocol::session_key(&endpoint.session.name).unwrap())
        .join("registry.json");
    serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap()["registry"]
        .take()
}

#[test]
fn external_graphical_pane_outlives_client_and_shell_and_closes_without_stopping_source_or_host() {
    let fixture = Fixture::new();
    let mut daemon = fixture.start_host();
    let mut shell = sleeping_spec(&fixture);
    shell.argv[2] = "printf ready > ready; IFS= read -r line".into();
    let endpoint = daemon.open("graphical", Some(shell));
    wait_for(&fixture.cwd.join("ready"), b"ready");
    let initial = registry(control(&endpoint.socket, Operation::Inspect));
    let launching_shell = &initial.panes[0].id;
    let workspace_id = &initial.workspaces[0].id;
    let initial_window = &initial.workspaces[0].windows[0];
    let terminal_leaf = initial_window.layout.clone().unwrap();

    let (source_path, source) = private_source(&fixture);
    check_source(&source_path, &source);
    let attach = Operation::GraphicalAttach {
        spec: attach_spec(&endpoint, &initial, &source_path),
    };
    assert!(
        !request(&endpoint.socket, attach.clone()).unwrap().ok,
        "legacy request could attach a graphical pane"
    );
    let (lifetime, client) = register_channel_client(&endpoint);
    activate_channel_client(&endpoint, &client);
    let created = graphical_send(&endpoint.socket, as_channel_client(&client, attach));
    let pane_id = created["pane_id"].as_str().unwrap().to_owned();
    let mixed = registry(created);
    assert_eq!(
        mixed.panes.len(),
        1,
        "attach fabricated a terminal execution"
    );
    let pane: &GraphicalPaneInfo = &mixed.graphical_panes[0];
    assert_eq!(pane.id, pane_id);
    assert_eq!(
        (&pane.workspace_id, &pane.window_id),
        (workspace_id, &initial_window.id)
    );
    let graphical_leaf = LayoutNode::Graphical {
        pane_id: pane_id.clone(),
    };
    let mixed_layout = LayoutNode::Split {
        axis: Axis::Horizontal,
        ratio: 375,
        first: Box::new(terminal_leaf.clone()),
        second: Box::new(graphical_leaf.clone()),
    };
    let owner = &mixed.workspaces[0];
    let window = &owner.windows[0];
    assert_eq!(window.layout.as_ref(), Some(&mixed_layout));
    assert!(
        !graphical_request(
            &endpoint.socket,
            Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Inspect
            }
        )
        .ok,
        "graphical pane admitted a terminal operation"
    );

    let legacy = control(
        &endpoint.socket,
        Operation::Wait {
            after: initial.revision,
            wait_ms: 0,
        },
    );
    assert!(legacy["registry"].get("graphical_panes").is_none());
    assert_eq!(
        registry(legacy).workspaces[0].windows[0].layout.as_ref(),
        Some(&terminal_leaf)
    );
    assert!(
        !request(&endpoint.socket, layout_update(owner, window, None))
            .unwrap()
            .ok
    );
    assert!(
        !request(
            &endpoint.socket,
            Operation::WorkspaceClose {
                workspace_id: workspace_id.clone(),
                expected_revision: owner.revision,
            }
        )
        .unwrap()
        .ok,
        "legacy close could retire a hidden graphical pane"
    );

    let inspected = graphical_send(
        &endpoint.socket,
        Operation::ControlInspect {
            query: InspectQuery {
                pane_id: Some(pane_id.clone()),
                detail: true,
                ..Default::default()
            },
        },
    );
    assert_eq!(
        inspected["items"][0]["detail"],
        serde_json::to_value(pane).unwrap()
    );
    assert!(
        !inspected
            .to_string()
            .contains(source_path.to_str().unwrap())
    );

    let other_window = control(
        &endpoint.socket,
        Operation::WindowCreate {
            workspace_id: workspace_id.clone(),
            expected_revision: owner.revision,
            name: Some("Other".into()),
            spec: sleeping_spec(&fixture),
        },
    );
    let other_id = other_window["window_id"].as_str().unwrap();
    let with_other = registry(graphical_send(&endpoint.socket, Operation::Inspect));
    let owner = &with_other.workspaces[0];
    let other = owner
        .windows
        .iter()
        .find(|window| window.id == other_id)
        .unwrap();
    assert!(
        !graphical_request(
            &endpoint.socket,
            layout_update(owner, other, Some(graphical_leaf.clone()))
        )
        .ok
    );
    control(
        &endpoint.socket,
        Operation::WindowClose {
            workspace_id: workspace_id.clone(),
            window_id: other.id.clone(),
            expected_revision: other.revision,
        },
    );

    let swapped = LayoutNode::Split {
        axis: Axis::Vertical,
        ratio: 625,
        first: Box::new(graphical_leaf.clone()),
        second: Box::new(terminal_leaf),
    };
    let before_exit = registry(graphical_send(
        &endpoint.socket,
        layout_update(owner, &owner.windows[0], Some(swapped.clone())),
    ));
    assert_eq!(
        before_exit.workspaces[0].windows[0].layout.as_ref(),
        Some(&swapped)
    );
    control(
        &endpoint.socket,
        as_channel_client(&client, Operation::ClientDetach),
    );
    drop(lifetime);
    let unchanged = registry(graphical_send(&endpoint.socket, Operation::Inspect));
    assert_eq!(
        unchanged.graphical_panes.as_slice(),
        std::slice::from_ref(pane)
    );

    control(
        &endpoint.socket,
        Operation::Pane {
            pane_id: launching_shell.clone(),
            request: PaneRequest::Input {
                view_id: String::new(),
                data: vec![b'\n'],
            },
        },
    );
    let mut revision = before_exit.revision;
    let deadline = Instant::now() + Duration::from_secs(5);
    let after_exit = loop {
        let snapshot = registry(graphical_send(
            &endpoint.socket,
            Operation::Wait {
                after: revision,
                wait_ms: 100,
            },
        ));
        if snapshot
            .panes
            .iter()
            .any(|pane| pane.id == *launching_shell && pane.status == PaneStatus::Exited)
        {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "launching shell did not exit");
        revision = snapshot.revision;
    };
    let owner = &after_exit.workspaces[0];
    assert_eq!(owner.windows[0].layout.as_ref(), Some(&graphical_leaf));
    assert_eq!(&after_exit.graphical_panes, std::slice::from_ref(pane));
    assert_eq!(
        durable_registry(&fixture, &endpoint)["workspaces"],
        serde_json::json!([])
    );
    let hidden = registry(graphical_send(
        &endpoint.socket,
        layout_update(owner, &owner.windows[0], None),
    ));
    assert_eq!(&hidden.graphical_panes, std::slice::from_ref(pane));
    let closed = registry(graphical_send(
        &endpoint.socket,
        Operation::PaneTerminate { pane_id },
    ));
    assert!(closed.workspaces.is_empty());
    assert!(closed.graphical_panes.is_empty());
    wait_for_retired_session(&mut daemon, &endpoint.socket);
    check_source(&source_path, &source);
    let replacement = daemon.open("after-graphical", None);
    assert_eq!(replacement.session.daemon_id, endpoint.session.daemon_id);
    daemon.shutdown_host();
}

#[test]
fn graphical_registration_and_layout_are_not_restored_or_adopted() {
    let fixture = Fixture::new();
    let mut daemon = fixture.start_host();
    let endpoint = daemon.open("restart-graphical", Some(sleeping_spec(&fixture)));
    let initial = registry(control(&endpoint.socket, Operation::Inspect));
    let workspace = &initial.workspaces[0];
    control(
        &endpoint.socket,
        Operation::WindowCreate {
            workspace_id: workspace.id.clone(),
            expected_revision: workspace.revision,
            name: Some("Other window".into()),
            spec: sleeping_spec(&fixture),
        },
    );
    control(
        &endpoint.socket,
        Operation::WorkspaceCreate {
            name: Some("Other workspace".into()),
            initial: Some(sleeping_spec(&fixture)),
        },
    );
    let initial = registry(control(&endpoint.socket, Operation::Inspect));
    let (source_path, source) = private_source(&fixture);
    let spec = attach_spec(&endpoint, &initial, &source_path);
    let attached = registry(graphical_send(
        &endpoint.socket,
        Operation::GraphicalAttach { spec: spec.clone() },
    ));
    let old = &attached.graphical_panes[0];
    let workspace = &attached.workspaces[0];
    let window = &workspace.windows[0];
    let spawned = graphical_send(
        &endpoint.socket,
        Operation::PaneSpawn {
            workspace_id: Some(workspace.id.clone()),
            window_id: Some(window.id.clone()),
            expected_revision: Some(window.revision),
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: sleeping_spec(&fixture),
            }],
            layout: Some(append_spawn_layout(window.layout.as_ref())),
        },
    );
    let terminal_layout = Some(LayoutNode::Split {
        axis: Axis::Horizontal,
        ratio: 500,
        first: Box::new(initial.workspaces[0].windows[0].layout.clone().unwrap()),
        second: Box::new(LayoutNode::Leaf {
            pane_id: spawned["pane_id"].as_str().unwrap().into(),
        }),
    });
    let mut expected = registry(spawned).workspaces;
    expected[0].windows[0].layout = terminal_layout;
    let saved = durable_registry(&fixture, &endpoint);
    assert!(saved.get("graphical_panes").is_none());
    let bytes = saved.to_string();
    for private in [source_path.to_str().unwrap(), &old.id, &old.source.id] {
        assert!(!bytes.contains(private));
    }
    let expected_workspaces = serde_json::to_value(expected).unwrap();
    let mut terminals = saved["workspaces"].clone();
    for workspace in terminals.as_array_mut().unwrap() {
        // This client doesn't negotiate chat panes, so only storage shows them.
        workspace["windows"]
            .as_array_mut()
            .unwrap()
            .retain(|window| window["layout"]["kind"] != "chat");
    }
    assert_eq!(terminals, expected_workspaces);

    control(&endpoint.socket, Operation::Shutdown);
    wait_for_retired_session(&mut daemon, &endpoint.socket);
    let recovered = daemon.open(&endpoint.session.name, None);
    assert_ne!(
        recovered.session.session_instance_id,
        endpoint.session.session_instance_id
    );
    let restored = registry(graphical_send(&recovered.socket, Operation::Inspect));
    assert!(restored.graphical_panes.is_empty());
    assert_eq!(
        serde_json::to_value(&restored.workspaces).unwrap(),
        expected_workspaces
    );
    assert!(!graphical_request(&recovered.socket, Operation::GraphicalAttach { spec }).ok);
    check_source(&source_path, &source);
    let fresh = registry(graphical_send(
        &recovered.socket,
        Operation::GraphicalAttach {
            spec: attach_spec(&recovered, &restored, &source_path),
        },
    ));
    assert_ne!(fresh.graphical_panes[0].source.id, old.source.id);
    assert!(fresh.graphical_panes[0].source.generation > old.source.generation);
    daemon.shutdown_host();
    check_source(&source_path, &source);
}
