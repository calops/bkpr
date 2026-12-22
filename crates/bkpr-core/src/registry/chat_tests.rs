use super::*;

const LEGACY: wire::ReplySupport = wire::ReplySupport {
    graphical_panes: true,
    chat_panes: false,
    authority_failure: true,
};

struct Chats {
    fixture: Fixture,
    workspace: String,
    shell: String,
}
impl Chats {
    fn new() -> Self {
        let fixture = Fixture::new();
        let created = send(
            &fixture.registry,
            Operation::WorkspaceCreate {
                name: None,
                initial: Some(spec(&fixture.home("shell"))),
            },
        );
        let text = |key: &str| created[key].as_str().unwrap().to_owned();
        Self {
            workspace: text("workspace_id"),
            shell: text("pane_id"),
            fixture,
        }
    }
    fn snapshot(&self) -> RegistrySnapshot {
        self.fixture.registry.snapshot().unwrap()
    }
    fn windows(&self) -> Vec<Window> {
        self.snapshot().workspaces[0].windows.clone()
    }
    fn open(&self, placement: ChatPlacement) -> Result<Value> {
        self.fixture
            .registry
            .request(Request::new(Operation::ChatOpen {
                workspace_id: self.workspace.clone(),
                placement,
            }))?
            .into_json()
    }
    fn beside(&self, window: &Window, pane: &str) -> ChatPlacement {
        ChatPlacement::Beside {
            window_id: window.id.clone(),
            expected_revision: window.revision,
            split: GraphicalSplit {
                pane_id: pane.into(),
                axis: Axis::Horizontal,
                ratio: 500,
            },
        }
    }
    fn close(&self, pane: &str) -> Value {
        send(
            &self.fixture.registry,
            Operation::PaneTerminate {
                pane_id: pane.into(),
            },
        )
    }
    fn chat(&self) -> ChatPaneInfo {
        self.snapshot().chat_panes[0].clone()
    }
}

#[test]
fn a_new_workspace_lists_its_chat_window_above_the_shell() {
    let chats = Chats::new();
    let windows = chats.windows();
    let names: Vec<_> = windows.iter().map(|window| window.name.as_str()).collect();
    assert_eq!(names, ["Chat", "Shell"]);
    assert_eq!(
        windows[0].layout,
        Some(LayoutNode::Chat {
            pane_id: chats.chat().id
        })
    );
    assert_eq!(
        windows[1].layout.as_ref().unwrap().pane_id(),
        Some(&*chats.shell)
    );
}

#[test]
fn chat_moves_beside_a_terminal_and_back_without_changing_identity() {
    let chats = Chats::new();
    let id = chats.chat().id;
    let shell = chats.windows().remove(1);
    chats.open(chats.beside(&shell, &chats.shell)).unwrap();
    let windows = chats.windows();
    assert_eq!(windows.len(), 1, "the empty chat window is removed");
    let layout = windows[0].layout.as_ref().unwrap();
    assert!(layout.contains(&id) && layout.contains(&chats.shell));
    // Pane metadata also advances the registry revision, so compare the window's.
    chats.open(ChatPlacement::Current).unwrap();
    let unchanged = chats.windows();
    assert_eq!(unchanged.len(), 1);
    assert_eq!(unchanged[0].revision, windows[0].revision);

    let stale = chats.open(chats.beside(&shell, &chats.shell)).unwrap_err();
    assert!(stale.to_string().contains("stale window revision"));
    assert!(chats.open(chats.beside(&windows[0], &id)).is_err());

    chats.open(ChatPlacement::Window).unwrap();
    let windows = chats.windows();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].layout, Some(LayoutNode::Chat { pane_id: id }));
    assert_eq!(windows[1].id, shell.id);
}

#[test]
fn closing_chat_keeps_the_workspace_and_reopening_restores_one_pane() {
    let chats = Chats::new();
    let first = chats.chat().id;
    chats.close(&first);
    assert!(chats.snapshot().chat_panes.is_empty());
    assert_eq!(chats.windows().len(), 1);
    assert!(!chats.fixture.registry.session_end_requested());
    let reopened = chats.open(ChatPlacement::Current).unwrap();
    assert_eq!(reopened["pane_id"], chats.chat().id);
    chats.open(ChatPlacement::Current).unwrap();
    assert_eq!(chats.snapshot().chat_panes.len(), 1);
    assert_eq!(chats.windows()[0].id, reopened["window_id"]);
}

#[test]
fn chat_never_keeps_a_workspace_without_executions_alive() {
    for beside in [false, true] {
        let chats = Chats::new();
        if beside {
            chats
                .open(chats.beside(&chats.windows()[1], &chats.shell))
                .unwrap();
        }
        let shell = chats.windows().pop().unwrap();
        if beside {
            chats.close(&chats.shell);
        } else {
            send(
                &chats.fixture.registry,
                Operation::WindowClose {
                    workspace_id: chats.workspace.clone(),
                    window_id: shell.id,
                    expected_revision: shell.revision,
                },
            );
        }
        let after = chats.snapshot();
        assert!(after.workspaces.is_empty() && after.chat_panes.is_empty());
        assert!(chats.fixture.registry.session_end_requested());
    }
}

#[test]
fn closing_a_window_shared_with_chat_drops_only_that_view() {
    let chats = Chats::new();
    let registry = &chats.fixture.registry;
    let revision = chats.snapshot().workspaces[0].revision;
    send(
        registry,
        Operation::WindowCreate {
            workspace_id: chats.workspace.clone(),
            expected_revision: revision,
            name: None,
            spec: spec(&chats.fixture.home("second")),
        },
    );
    chats
        .open(chats.beside(&chats.windows()[1], &chats.shell))
        .unwrap();
    let shared = chats.windows().remove(0);
    send(
        registry,
        Operation::WindowClose {
            workspace_id: chats.workspace.clone(),
            window_id: shared.id,
            expected_revision: shared.revision,
        },
    );
    assert!(chats.snapshot().chat_panes.is_empty());
    assert_eq!(chats.windows().len(), 1);
    chats.open(ChatPlacement::Current).unwrap();
    assert_eq!(chats.windows().len(), 2);
}

#[test]
fn clients_without_chat_support_see_no_chat_and_cannot_discard_it() {
    let chats = Chats::new();
    let registry = &chats.fixture.registry;
    let native = |operation| {
        registry
            .request_native(Request::new(operation), LEGACY, || Ok(()))
            .and_then(Payload::into_json)
    };
    let seen = native(Operation::Inspect).unwrap()["registry"].clone();
    assert!(seen.get("chat_panes").is_none());
    assert_eq!(
        seen["workspaces"][0]["windows"].as_array().unwrap().len(),
        1
    );

    chats
        .open(chats.beside(&chats.windows()[1], &chats.shell))
        .unwrap();
    let seen = native(Operation::Inspect).unwrap()["registry"].clone();
    let window = &seen["workspaces"][0]["windows"][0];
    assert_eq!(
        window["layout"],
        json!({"kind": "leaf", "pane_id": chats.shell})
    );
    let refused = native(Operation::LayoutUpdate {
        workspace_id: chats.workspace.clone(),
        window_id: window["id"].as_str().unwrap().into(),
        expected_revision: window["revision"].as_u64().unwrap(),
        layout: serde_json::from_value(window["layout"].clone()).unwrap(),
    })
    .unwrap_err();
    assert!(refused.to_string().contains("chat-pane-capable client"));
    let refused = native(Operation::WindowClose {
        workspace_id: chats.workspace.clone(),
        window_id: window["id"].as_str().unwrap().into(),
        expected_revision: window["revision"].as_u64().unwrap(),
    })
    .unwrap_err();
    assert!(refused.to_string().contains("chat-pane-capable client"));
    let refused = native(Operation::PaneTerminate {
        pane_id: chats.chat().id,
    })
    .unwrap_err();
    assert!(refused.to_string().contains("chat-pane-capable client"));
    assert_eq!(chats.snapshot().panes.len(), 1, "nothing was closed");
    assert!(
        chats.windows()[0]
            .layout
            .as_ref()
            .unwrap()
            .contains(&chats.chat().id)
    );
}

#[test]
fn saved_workspaces_gain_a_chat_window_once_and_keep_a_later_closure() {
    let root = private_tempdir();
    let registry = Registry::open(root.path()).unwrap();
    let workspace = create(&registry, "saved");
    let (pane, window) = unavailable(&registry, &workspace, root.path());
    let path = root.path().join("registry.json");
    drop(registry);
    let read = || -> Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
    let mut old = read();
    old["version"] = json!(4);
    before_chat(&mut old);
    let directories = old["directories"].clone();
    fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

    let registry = Registry::open(root.path()).unwrap();
    let upgraded = registry.snapshot().unwrap();
    let windows = &upgraded.workspaces[0].windows;
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].id, upgraded.chat_panes[0].window_id);
    assert_eq!(windows[1].id, window);
    assert_eq!(windows[1].layout, Some(LayoutNode::Leaf { pane_id: pane }));
    assert_eq!(read()["directories"], directories);
    send(
        &registry,
        Operation::PaneTerminate {
            pane_id: upgraded.chat_panes[0].id.clone(),
        },
    );
    drop(registry);
    let registry = Registry::open(root.path()).unwrap();
    let restored = registry.snapshot().unwrap();
    assert!(restored.chat_panes.is_empty());
    assert_eq!(restored.workspaces[0].windows.len(), 1);
}

#[test]
fn a_workspace_left_with_only_displays_and_chat_is_not_saved() {
    let chats = Chats::new();
    let registry = &chats.fixture.registry;
    let window = chats.windows().remove(1);
    let socket = chats.fixture.home("display.sock");
    let _source = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    send(
        registry,
        Operation::GraphicalAttach {
            spec: GraphicalAttachSpec {
                placement: GraphicalPlacement {
                    session_instance_id: registry.inner.session.session_instance_id.clone(),
                    workspace_id: chats.workspace.clone(),
                    window_id: String::new(),
                    expected_revision: chats.snapshot().workspaces[0].revision,
                    split: None,
                    new_window: true,
                },
                title: "Display".into(),
                socket,
            },
        },
    );
    assert_eq!(chats.windows().len(), 3);
    send(
        registry,
        Operation::WindowClose {
            workspace_id: chats.workspace.clone(),
            window_id: window.id,
            expected_revision: window.revision,
        },
    );
    assert_eq!(chats.windows().len(), 2, "the display keeps the workspace");
    let saved: Value = serde_json::from_slice(
        &fs::read(chats.fixture._root.path().join("registry.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["registry"]["workspaces"], json!([]));
    assert!(
        saved["registry"]
            .get("chat_panes")
            .is_none_or(|panes| panes == &json!([]))
    );
}

/// Send as an author who can't speak for the user.
fn send_as(chats: &Chats, author: chat::Author, operation: Operation) -> Result<Value> {
    chats
        .fixture
        .registry
        .request_for_client(Request::new(operation), None, FULL_REPLY, author)?
        .into_json()
}

#[test]
fn only_the_user_changes_whether_the_chat_is_displayed() {
    for author in [chat::Author::Agent, chat::Author::Unverified] {
        let chats = Chats::new();
        chats
            .open(chats.beside(&chats.windows()[1], &chats.shell))
            .unwrap();
        let chat = chats.chat().id;
        let shell = LayoutNode::Leaf {
            pane_id: chats.shell.clone(),
        };
        let update = |layout: LayoutNode| {
            let window = chats.windows().remove(0);
            Operation::LayoutUpdate {
                workspace_id: chats.workspace.clone(),
                window_id: window.id,
                expected_revision: window.revision,
                layout: Some(layout),
            }
        };
        let spawn = |name: &str, kept: SpawnLayoutNode| {
            let window = chats.windows().remove(0);
            Operation::PaneSpawn {
                workspace_id: Some(chats.workspace.clone()),
                window_id: Some(window.id),
                expected_revision: Some(window.revision),
                panes: vec![PaneSpawnEntry {
                    reference: "new".into(),
                    spec: spec(&chats.fixture.home(name)),
                }],
                layout: Some(SpawnLayoutNode::Split {
                    axis: Axis::Horizontal,
                    ratio: 500,
                    first: Box::new(kept),
                    second: Box::new(SpawnLayoutNode::New {
                        reference: "new".into(),
                    }),
                }),
            }
        };
        let existing = |id: &str| SpawnLayoutNode::Existing { pane_id: id.into() };
        let both = SpawnLayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(existing(&chats.shell)),
            second: Box::new(existing(&chat)),
        };
        let refuse = |operation: Operation| {
            let before = json!(chats.windows());
            let panes = chats.snapshot().panes.len();
            assert!(send_as(&chats, author, operation).is_err());
            assert_eq!(json!(chats.windows()), before);
            assert_eq!(chats.snapshot().panes.len(), panes);
        };
        let shown = chats.windows()[0].layout.clone().unwrap();

        refuse(update(shell.clone()));
        refuse(spawn("hide", existing(&chats.shell)));
        let window = chats.windows().remove(0);
        refuse(Operation::WindowClose {
            workspace_id: chats.workspace.clone(),
            window_id: window.id,
            expected_revision: window.revision,
        });
        refuse(Operation::ChatOpen {
            workspace_id: chats.workspace.clone(),
            placement: ChatPlacement::Window,
        });
        refuse(Operation::PaneTerminate {
            pane_id: chat.clone(),
        });
        send_as(&chats, author, update(shown.clone())).unwrap();

        // The user hides the chat; nobody else may bring it back.
        send(&chats.fixture.registry, update(shell.clone()));
        refuse(update(shown));
        refuse(spawn("show", both.clone()));
        send_as(&chats, author, update(shell)).unwrap();
        chats.open(ChatPlacement::Current).unwrap();
        assert_eq!(chats.chat().id, chat);

        let shell_window = chats
            .windows()
            .into_iter()
            .find(|window| window.id != chats.chat().window_id)
            .unwrap();
        chats
            .open(chats.beside(&shell_window, &chats.shell))
            .unwrap();
        send_as(&chats, author, spawn("sibling", both)).unwrap();
        assert_eq!(chats.snapshot().panes.len(), 2);
    }
}

#[test]
fn opening_a_chat_that_was_just_reopened_elsewhere_leaves_it_there() {
    let chats = Chats::new();
    chats.close(&chats.chat().id);
    let registry = &chats.fixture.registry;
    let placed = std::thread::scope(|scope| {
        let transaction = registry.inner.transaction.lock().unwrap();
        let opening = scope.spawn(|| chats.open(ChatPlacement::Current).unwrap());
        // Let the opener reach the writer before another open commits. A slow
        // opener sees the committed split too, so this can't fail spuriously.
        std::thread::sleep(Duration::from_millis(50));
        let target = chats.beside(&chats.windows()[0], &chats.shell);
        chat::open(
            &mut registry.inner.state.lock().unwrap().record.registry,
            &chats.workspace,
            target,
        )
        .unwrap();
        let placed = json!(chats.windows());
        drop(transaction);
        opening.join().unwrap();
        placed
    });
    assert_eq!(json!(chats.windows()), placed);
}

#[test]
fn a_nearly_full_older_record_still_opens_with_its_chats() {
    let root = private_tempdir();
    let registry = Registry::open(root.path()).unwrap();
    create(&registry, "first");
    let path = root.path().join("registry.json");
    drop(registry);
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    old["version"] = json!(4);
    before_chat(&mut old);
    let workspace = |index: usize, name: String| {
        let windows: Vec<_> = (0..8)
            .map(|window| {
                json!({
                    "id": Uuid::new_v4().to_string(),
                    "name": format!("Window {window}"),
                    "revision": 1,
                    "layout": null,
                })
            })
            .collect();
        json!({
            "id": Uuid::new_v4().to_string(),
            "name": format!("{index}{name}"),
            "revision": 1,
            "windows": windows,
        })
    };
    let count = 4000;
    old["registry"]["workspaces"] = (0..count)
        .map(|index| workspace(index, String::new()))
        .collect();
    // Spend what is left of the old limit on workspace names.
    let spare = MAX_RECORD as usize - serde_json::to_vec(&old).unwrap().len();
    let workspaces = old["registry"]["workspaces"].as_array_mut().unwrap();
    for (index, entry) in workspaces.iter_mut().enumerate() {
        let padding = spare / count + usize::from(index < spare % count);
        entry["name"] = json!(format!("{index}{}", "x".repeat(padding)));
    }
    let bytes = serde_json::to_vec(&old).unwrap();
    assert_eq!(bytes.len() as u64, MAX_RECORD);
    fs::write(&path, bytes).unwrap();

    let registry = Registry::open(root.path()).unwrap();
    assert_eq!(registry.snapshot().unwrap().chat_panes.len(), count);
    assert!(fs::metadata(&path).unwrap().len() > MAX_RECORD);
    drop(registry);
    let registry = Registry::open(root.path()).unwrap();
    let snapshot = registry.snapshot().unwrap();
    assert_eq!(snapshot.chat_panes.len(), count);
    let rename = |name: String| {
        let target = &registry.snapshot().unwrap().workspaces[0];
        registry.request(Request::new(Operation::WorkspaceRename {
            workspace_id: target.id.clone(),
            expected_revision: target.revision,
            name,
        }))
    };
    let name = snapshot.workspaces[0].name.clone();
    let refused = rename(format!("{name}{}", "y".repeat(8))).unwrap_err();
    let refused = format!("{refused:#}");
    assert!(refused.contains("registry file limit"), "{refused}");
    drop(registry);

    // The chats' extra room doesn't admit a larger record on load either.
    let mut large: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    large["registry"]["workspaces"][0]["name"] = json!(format!("{name}{}", "y".repeat(8)));
    let bytes = serde_json::to_vec(&large).unwrap();
    fs::write(&path, &bytes).unwrap();
    let refused = Registry::open(root.path()).err().expect("oversized record");
    let refused = format!("{refused:#}");
    assert!(refused.contains("registry file limit"), "{refused}");
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "the refused record changed"
    );
}
