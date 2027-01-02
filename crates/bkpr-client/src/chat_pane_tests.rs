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
            open_questions: None,
            question_change: 0,
        },
    )]));
}

fn paint_chat(app: &mut App, size: Size) -> Rect {
    let rect = app.chat_rect(size).unwrap();
    app.chat.paint(
        rect,
        size,
        &Theme::default(),
        false,
        false,
        true,
        [ColorSource::Default; 3],
    );
    rect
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
    let rect = paint_chat(&mut app, pointer.size);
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

/// Refuse to open the chat, then report the daemon's capabilities.
fn refused_chat(capabilities: serde_json::Value) -> String {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.registry.chat_panes.clear();
    app.registry.workspaces[0].windows.remove(0);
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("chat.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    app.socket = Endpoint::unmanaged(&socket);
    let server = std::thread::spawn(move || {
        for result in [None, Some(capabilities)] {
            let (mut stream, _) = listener.accept().unwrap();
            read_resize_request(&mut stream);
            transport::test_wire::write_response(
                &mut stream,
                &Response {
                    version: PROTOCOL_VERSION,
                    ok: result.is_some(),
                    error: result.is_none().then(|| "refused".into()),
                    result: result.map(Into::into),
                    failure: None,
                },
            )
            .unwrap();
        }
    });
    app.open_chat("resize".into(), None).unwrap();
    wait_background(&mut app, "manage:workspace:resize");
    server.join().unwrap();
    let store = app.diagnostics.lock().unwrap();
    store
        .get(store.latest().unwrap())
        .unwrap()
        .summary
        .to_string()
}

#[test]
fn only_a_daemon_without_chat_panes_gets_the_restart_hint() {
    let old = refused_chat(serde_json::json!({ "supports_graphical_panes": true }));
    assert!(old.contains("bkpr daemon restart"), "{old}");
    let current = refused_chat(serde_json::json!({ "supports_chat_panes": true }));
    assert!(!current.contains("restart"), "{current}");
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
fn a_read_only_client_keeps_reading_a_chat_that_others_close_and_reopen() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    app.options.read_only = true;
    app.switch_window("chat-window".into());
    let open = app.registry.clone();
    let mut closed = open.clone();
    closed.revision += 1;
    closed.chat_panes.clear();
    closed.workspaces[0].windows.remove(0);
    let update = |app: &mut App, registry| {
        app.apply_registry_update(
            RegistryUpdate {
                registry,
                gui_selection: None,
            },
            true,
        );
    };

    update(&mut app, closed);
    assert!(app.chat_active(), "the reader lost its chat");
    assert_eq!(app.chat.workspace(), Some("resize"));
    app.focus("focused-pane".into());
    app.switch_window("resize-window".into());
    physical_keys(&mut app, b"\x02c").unwrap();
    assert!(app.chat_active(), "the closed chat can still be read");
    assert!(app.management.is_empty(), "reading changed the workspace");

    let mut reopened = open;
    reopened.revision = app.registry.revision + 1;
    update(&mut app, reopened);
    assert_eq!(app.state.focused.as_deref(), Some("chat"));
    assert!(app.chat_active());
    assert_eq!(
        app.registry
            .chat_panes
            .iter()
            .filter(|pane| pane.workspace_id == "resize")
            .count(),
        1
    );
}

#[test]
fn a_chat_without_room_on_screen_takes_no_input() {
    let (mut app, capture) = fixture();
    chat_beside_terminals(&mut app);
    add_channel(&mut app);
    app.focus("chat".into());
    let tiny = Size {
        cols: 4,
        rows: 3,
        ..size()
    };
    assert!(!app.rects(tiny).iter().any(|(id, _)| id == "chat"));
    physical_keys(&mut app, b"seen").unwrap();
    app.observe_chat_geometry(&app.rects(tiny));
    app.key(key("KeyX"), &mut Vec::new(), tiny, &[]).unwrap();
    app.bracketed_paste("pasted".into()).unwrap();
    assert!(!app.chat_active());
    assert_eq!(app.state.focused.as_deref(), Some("chat"));
    assert_no_application_input(&capture);

    app.observe_chat_geometry(&app.rects(size()));
    assert!(app.chat_active());
    assert_eq!(draft(&app), "seen", "an invisible composer took the key");
}

#[test]
fn escape_leaves_a_zoomed_chat_that_offers_an_invitation() {
    use bkpr_protocol::channels::MembershipMode;
    let (mut app, _capture) = fixture();
    let pointer = chat_beside_terminals(&mut app);
    add_channel(&mut app);
    let mut summary = app
        .chat
        .channel("resize", &bkpr_protocol::channels::ChannelId("desk".into()))
        .unwrap()
        .clone();
    summary.membership = MembershipMode::Explicit;
    app.chat
        .replace_catalog(HashMap::from([(summary.id.clone(), summary)]));
    app.chat.set_roles_enabled(true);
    app.focus("chat".into());
    app.toggle_zoom().unwrap();
    paint_chat(&mut app, pointer.size);
    assert_eq!(app.guide_context(), crate::keyguide::Context::ChatInvite);
    app.key(key("Escape"), &mut Vec::new(), pointer.size, &[])
        .unwrap();
    assert!(!app.state.zoomed());
}

#[test]
fn the_workspace_menu_opens_the_chat_pane() {
    let (mut app, _capture) = fixture();
    chat_layout(&mut app);
    publish_test_tree(&mut app);
    let target = SidebarTarget::Workspace("resize".into());
    let choose = |app: &mut App| {
        app.open_sidebar_menu(
            Some(TreeTarget {
                owner: app.tree_owner(),
                node: TreeNode::Native(target.clone()),
            }),
            (0, 0),
            size(),
        );
        let menu = app.sidebar_menu.as_mut().expect("workspace menu");
        let listed = (0..16).any(|_| {
            let found = menu.widget.selected() == Some(&crate::keyguide::Action::OpenChat);
            if !found {
                menu.widget.navigate(true);
            }
            found
        });
        assert!(listed, "the workspace menu can't open the chat");
        app.key(key("Enter"), &mut Vec::new(), size(), &[]).unwrap();
        let Some(SessionAction::Tree { action, .. }) = app.session_action.take() else {
            panic!("the menu didn't dispatch");
        };
        app.dispatch_tree_action(Some(&target), action, size(), false)
            .unwrap();
    };
    choose(&mut app);
    assert!(app.chat_active(), "a displayed chat is focused");
    assert!(app.management.is_empty());

    app.registry.chat_panes.clear();
    app.registry.workspaces[0].windows.remove(0);
    app.switch_window("resize-window".into());
    publish_test_tree(&mut app);
    choose(&mut app);
    assert!(!app.management.is_empty(), "a closed chat is reopened");
}

/// Give the chat window's pane exactly `rows` content rows.
fn chat_rows(app: &mut App, rows: u16) -> Size {
    let screen = (1..200)
        .map(|height| Size {
            rows: height,
            ..size()
        })
        .find(|screen| {
            app.rects(*screen)
                .iter()
                .any(|(id, outer)| id == "chat" && app.chat_content(*outer).height == rows)
        })
        .expect("a screen with this chat height");
    app.observe_chat_geometry(&app.rects(screen));
    screen
}

#[test]
fn a_chat_with_only_history_on_screen_keeps_commands_but_takes_no_text() {
    let (mut app, capture) = fixture();
    chat_layout(&mut app);
    add_channel(&mut app);
    app.switch_window("chat-window".into());
    app.observe_chat_geometry(&app.rects(size()));
    app.bracketed_paste("kept".into()).unwrap();
    assert_eq!(draft(&app), "kept");

    // A paste in the same turn as the resize sees the new height first.
    let screen = chat_rows(&mut app, 1);
    app.bracketed_paste("lost".into()).unwrap();
    app.composer_paste_start(b"5522;type=read:status=OK:pw=token", false);
    assert!(app.composer_paste.is_none());
    assert!(app.chat_active(), "the chat still owns its keys");
    app.key(key("KeyX"), &mut Vec::new(), screen, &[]).unwrap();
    app.key(key("Backspace"), &mut Vec::new(), screen, &[])
        .unwrap();
    app.key(key("Enter"), &mut Vec::new(), screen, &[]).unwrap();
    assert_eq!(draft(&app), "kept");
    use crate::keyguide::ChatAction;
    assert!(app.chat.supports(ChatAction::MarkRead, false));
    assert!(app.chat.supports(ChatAction::ChannelChooser, false));
    assert!(!app.chat.supports(ChatAction::Send, false));
    assert_no_application_input(&capture);

    chat_rows(&mut app, 2);
    app.bracketed_paste("!".into()).unwrap();
    assert_eq!(draft(&app), "kept!");
    // The status line takes the second row back from the composer.
    app.chat.catalog_error(&anyhow::anyhow!("offline"));
    app.bracketed_paste("?".into()).unwrap();
    assert_eq!(draft(&app), "kept!");
}

#[test]
fn a_notification_jump_survives_until_the_chat_has_room() {
    let (mut app, _capture) = fixture();
    chat_beside_terminals(&mut app);
    add_channel(&mut app);
    app.focus("chat".into());
    let tiny = Size {
        cols: 4,
        rows: 3,
        ..size()
    };
    app.observe_chat_geometry(&app.rects(tiny));
    app.open_chat(
        "resize".into(),
        Some(chat::Jump {
            workspace: "resize".into(),
            channel: bkpr_protocol::channels::ChannelId("desk".into()),
            message: bkpr_protocol::channels::MessageId("asked".into()),
            sequence: 7,
        }),
    )
    .unwrap();
    app.observe_chat_geometry(&app.rects(tiny));
    assert!(!app.chat_active());
    assert!(app.chat.jumping(), "the notified message was dropped");
    app.observe_chat_geometry(&app.rects(size()));
    assert!(app.chat_active());
    assert!(app.chat.jumping());

    app.observe_chat_geometry(&app.rects(tiny));
    app.switch("other".into());
    assert!(!app.chat.jumping(), "a jump outlived its workspace");
}

#[test]
fn closing_a_focused_split_chat_hands_focus_and_size_to_its_neighbour() {
    let (mut app, _capture) = fixture();
    chat_beside_terminals(&mut app);
    app.focus("chat".into());
    let window = app.state.window.clone();
    let mut closed = app.registry.clone();
    closed.revision += 1;
    closed.chat_panes.clear();
    let layout = &mut closed.workspaces[0].windows[0].layout;
    let Some(LayoutNode::Split { first, .. }) = layout.take() else {
        panic!("expected a split");
    };
    *layout = Some(*first);
    app.layout_activation_pending = None;
    managed(&mut app, closed, |app| {
        app.operation(Operation::PaneTerminate {
            pane_id: "chat".into(),
        })
        .unwrap()
    });
    assert_eq!(app.state.window, window);
    assert_ne!(app.state.focused.as_deref(), Some("chat"));
    assert_eq!(app.layout_activation_pending, Some(app.selection_epoch));
}
