/// `focused-pane` and `beta` side by side, the workspace chat in its own window
/// ahead of them, and the terminals focused.
fn chat_layout(app: &mut App) -> PointerFixture {
    let mut pointer = resize_fixture(app);
    app.registry.workspaces[0].windows.insert(
        0,
        Window {
            id: "chat-window".into(),
            name: "Chat".into(),
            revision: 1,
            layout: Some(LayoutNode::Chat {
                pane_id: "chat".into(),
            }),
        },
    );
    app.registry.chat_panes.push(ChatPaneInfo {
        id: "chat".into(),
        workspace_id: "resize".into(),
        window_id: "chat-window".into(),
    });
    app.registry.revision += 1;
    app.state = Controller::new(&app.registry);
    app.sync_chat();
    pointer.rects = app.rects(pointer.size);
    pointer
}

/// Put the chat to the right of the terminals' own split.
fn chat_beside_terminals(app: &mut App) -> PointerFixture {
    let mut pointer = chat_layout(app);
    let workspace = &mut app.registry.workspaces[0];
    let chat = workspace.windows.remove(0).layout.unwrap();
    let window = &mut workspace.windows[0];
    let terminals = window.layout.take().unwrap();
    window.layout = Some(LayoutNode::Split {
        axis: Axis::Horizontal,
        ratio: 500,
        first: Box::new(terminals),
        second: Box::new(chat),
    });
    app.registry.chat_panes[0].window_id = window.id.clone();
    app.registry.revision += 1;
    app.state = Controller::new(&app.registry);
    app.sync_chat();
    pointer.rects = app.rects(pointer.size);
    pointer
}

fn sidebar_action(app: &mut App, target: SidebarTarget, action: crate::keyguide::Action) {
    app.dispatch_tree_action(Some(&target), action, size(), false)
        .unwrap();
}

/// Run `act` against a daemon that answers one operation with `registry`.
fn managed(
    app: &mut App,
    registry: RegistrySnapshot,
    act: impl FnOnce(&mut App),
) -> Operation {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("chat.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    app.socket = Endpoint::unmanaged(&socket);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let operation = read_resize_request(&mut stream);
        transport::test_wire::write_response(
            &mut stream,
            &Response {
                version: PROTOCOL_VERSION,
                ok: true,
                result: Some(
                    serde_json::json!({ "registry": registry, "pane_id": "chat" }).into(),
                ),
                error: None,
                failure: None,
            },
        )
        .unwrap();
        operation
    });
    act(app);
    let keys: Vec<_> = app.management.keys().cloned().collect();
    for key in keys {
        wait_background(app, &key);
    }
    server.join().unwrap()
}

fn add_channel(app: &mut App) {
    use bkpr_protocol::channels::{ChannelId, ChannelSummary, MembershipMode};
    let id = ChannelId("desk".into());
    app.chat.replace_catalog(HashMap::from([(
        id.clone(),
        ChannelSummary {
            id,
            workspace_id: "resize".into(),
            name: "#desk".into(),
            membership: MembershipMode::WorkspaceWide,
            settings: Default::default(),
            last_sequence: 0,
            read_through: 0,
            unread_attention: false,
            direct: false,
            role_thread: None,
            unread_attention_count: 0,
        },
    )]));
}

fn draft(app: &App) -> String {
    chat::tests::draft_text_and_error(&app.chat).0.to_owned()
}

#[test]
fn a_chat_window_leads_but_the_shell_keeps_initial_focus() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    assert_eq!(app.state.window.as_deref(), Some("resize-window"));
    assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
    assert!(!app.chat.visible());
}

#[test]
fn typing_follows_focus_between_a_chat_and_its_terminal_sibling() {
    let (mut app, capture) = fixture();
    chat_beside_terminals(&mut app);
    add_channel(&mut app);
    assert!(app.chat.visible(), "a displayed chat is live before focus");
    assert!(!app.chat_active());
    assert!(app.active().is_some());

    app.focus("chat".into());
    assert!(app.chat_active());
    assert!(app.active().is_none(), "terminal kept the input route");
    physical_keys(&mut app, b"hello").unwrap();
    assert_no_application_input(&capture);
    assert_eq!(draft(&app), "hello");

    app.focus("beta".into());
    assert!(app.chat.visible(), "an unfocused chat stays displayed");
    physical_keys(&mut app, b"x").unwrap();
    assert!(
        std::iter::from_fn(|| capture.try_recv().ok()).any(|operation| matches!(
            operation,
            Operation::Pane { pane_id, request: PaneRequest::Key { .. } } if pane_id == "beta"
        ))
    );
    assert_eq!(draft(&app), "hello");
}

#[test]
fn a_draft_survives_hiding_and_redisplaying_the_chat() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.switch_window("chat-window".into());
    add_channel(&mut app);
    assert!(app.chat_active());
    physical_keys(&mut app, b"unsent").unwrap();
    app.switch_window("resize-window".into());
    assert!(!app.chat.visible());
    app.switch_window("chat-window".into());
    assert!(app.chat_active());
    assert_eq!(draft(&app), "unsent");
}

#[test]
fn clicking_a_chat_beside_a_terminal_focuses_it() {
    let (mut app, capture) = fixture();
    let mut pointer = chat_beside_terminals(&mut app);
    add_channel(&mut app);
    let rect = app.chat_rect(pointer.size).unwrap();
    app.chat.paint(
        rect,
        pointer.size,
        &Theme::default(),
        false,
        false,
        true,
        [ColorSource::Default; 3],
    );
    pointer.hits = Scene {
        size: pointer.size,
        surfaces: vec![Surface {
            palette: None,
            id: CHAT_CELLS,
            content: SurfaceContent::Cells,
            rect,
            frame: &app.chat.surface().frame,
            selection: &[],
            search: &[],
            focused: false,
            faint: false,
        }],
    }
    .hit_map();
    pointer.send(&mut app, 0, rect.x + 3, rect.y + 3, false);
    assert!(app.chat_active());
    pointer.send(&mut app, 0, rect.x + 3, rect.y + 3, true);
    assert_no_application_input(&capture);
}

#[test]
fn a_zoomed_chat_fills_the_window_until_escape() {
    let (mut app, _capture) = fixture();
    let pointer = chat_beside_terminals(&mut app);
    app.focus("chat".into());
    assert!(app.supports_action(crate::keyguide::Action::ToggleZoom));
    app.toggle_zoom().unwrap();
    assert!(app.chat_active());
    assert_eq!(app.rects(pointer.size).len(), 1);
    app.key(key("Escape"), &mut Vec::new(), pointer.size, &[])
        .unwrap();
    assert!(!app.state.zoomed());
    assert!(app.chat_active());
    app.key(key("Escape"), &mut Vec::new(), pointer.size, &[])
        .unwrap();
    assert!(app.chat_active(), "Escape left the chat pane");
    app.focus("beta".into());
    app.toggle_zoom().unwrap();
    assert!(!app.chat.visible(), "a covered chat is not presented");
}

#[test]
fn a_workspace_row_selects_its_last_window_and_never_moves_current_focus() {
    use crate::keyguide::Action;
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.registry.workspaces[1].windows = vec![Window {
        id: "other-window".into(),
        name: "Shell".into(),
        revision: 1,
        layout: None,
    }];
    app.switch_window("chat-window".into());
    let row = |id: &str| SidebarTarget::Workspace(id.into());
    sidebar_action(&mut app, row("resize"), Action::ActivateSelected);
    assert!(app.chat_active(), "the active workspace's row moved focus");

    sidebar_action(&mut app, row("other"), Action::ActivateSelected);
    assert_eq!(app.state.window.as_deref(), Some("other-window"));
    assert!(!app.chat.visible());
    sidebar_action(&mut app, row("resize"), Action::ActivateSelected);
    assert_eq!(app.state.window.as_deref(), Some("chat-window"));
    assert!(app.chat_active());
}

#[test]
fn activating_the_chat_row_focuses_its_pane() {
    use crate::keyguide::Action;
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    let row = SidebarTarget::Pane {
        workspace: "resize".into(),
        pane: "chat".into(),
    };
    sidebar_action(&mut app, row, Action::ActivateSelected);
    assert_eq!(app.state.window.as_deref(), Some("chat-window"));
    assert!(app.chat_active());
}

#[test]
fn moving_the_chat_goes_beside_the_focused_pane_and_back_to_its_own_window() {
    let (mut app, _capture) = fixture();
    chat_beside_terminals(&mut app);
    let beside = app.registry.clone();
    chat_layout(&mut app);
    app.registry
        .chat_panes
        .retain(|pane| pane.window_id == "chat-window");
    let own = app.registry.clone();

    let mut reply = beside;
    reply.revision = own.revision + 1;
    let operation = managed(&mut app, reply, |app| app.move_chat().unwrap());
    assert!(matches!(
        operation,
        Operation::ChatOpen {
            workspace_id,
            placement: ChatPlacement::Beside { window_id, expected_revision: 7, split },
        } if workspace_id == "resize"
            && window_id == "resize-window"
            && split.pane_id == "focused-pane"
            && split.axis == Axis::Horizontal
    ));
    assert!(app.chat_active(), "the moved chat was not selected");
    assert_eq!(app.state.window.as_deref(), Some("resize-window"));

    let mut reply = own;
    reply.revision = app.registry.revision + 1;
    let operation = managed(&mut app, reply, |app| app.move_chat().unwrap());
    assert!(matches!(
        operation,
        Operation::ChatOpen { placement: ChatPlacement::Window, .. }
    ));
    assert_eq!(app.state.window.as_deref(), Some("chat-window"));
    app.move_chat().unwrap();
    assert!(app.management.is_empty(), "it already has its own window");
}

#[test]
fn removing_the_focused_chat_closes_it_and_its_key_reopens_it() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    let open = app.registry.clone();
    let mut closed = open.clone();
    closed.revision += 1;
    closed.chat_panes.clear();
    closed.workspaces[0].windows.remove(0);
    app.switch_window("chat-window".into());
    app.layout_activation_pending = None;

    let operation = managed(&mut app, closed, |app| {
        physical_keys(app, b"\x02x").unwrap();
    });
    assert!(matches!(operation, Operation::PaneTerminate { pane_id } if pane_id == "chat"));
    assert!(!app.chat.visible());
    assert_eq!(app.state.focused.as_deref(), Some("focused-pane"));
    assert!(
        app.layout_activation_pending.is_some(),
        "the window behind the chat takes sizing and focus"
    );

    let mut reopened = open;
    reopened.revision = app.registry.revision + 1;
    let operation = managed(&mut app, reopened, |app| {
        physical_keys(app, b"\x02c").unwrap();
    });
    assert!(matches!(
        operation,
        Operation::ChatOpen { placement: ChatPlacement::Current, .. }
    ));
    assert!(app.chat_active());
}

#[test]
fn a_refused_chat_on_an_older_daemon_suggests_restarting_it() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.registry.chat_panes.clear();
    app.registry.workspaces[0].windows.remove(0);
    app.socket = Endpoint::unmanaged(Path::new("/nonexistent/bkpr-chat.sock"));
    app.open_chat("resize".into(), None).unwrap();
    wait_background(&mut app, "manage:workspace:resize");
    let store = app.diagnostics.lock().unwrap();
    let incident = store.get(store.latest().unwrap()).unwrap();
    assert!(incident.summary.contains("bkpr daemon restart"));
}

#[test]
fn cycling_between_focused_chats_never_types_into_the_previous_workspace() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.registry.workspaces[1].windows = vec![Window {
        id: "other-window".into(),
        name: "Chat".into(),
        revision: 1,
        layout: Some(LayoutNode::Chat {
            pane_id: "other-chat".into(),
        }),
    }];
    app.registry.chat_panes.push(ChatPaneInfo {
        id: "other-chat".into(),
        workspace_id: "other".into(),
        window_id: "other-window".into(),
    });
    app.switch_window("chat-window".into());
    assert_eq!(app.chat.workspace(), Some("resize"));
    physical_keys(&mut app, b"\x02]").unwrap();
    assert!(app.chat_active());
    assert_eq!(app.chat.workspace(), Some("other"));

    app.state.cycle_workspace(&app.registry, 1);
    assert!(!app.chat_active(), "a stale chat view accepted input");
}

#[test]
fn a_focused_chat_launches_where_its_workspace_works() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.switch_window("chat-window".into());
    let origin = app.launch_origin().unwrap();
    assert_eq!(origin.workspace_id.as_deref(), Some("resize"));
}

#[test]
fn a_read_only_client_is_told_it_cannot_reopen_the_chat() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.registry.chat_panes.clear();
    app.registry.workspaces[0].windows.remove(0);
    app.options.read_only = true;
    app.open_chat("resize".into(), None).unwrap();
    assert!(app.management.is_empty());
}
