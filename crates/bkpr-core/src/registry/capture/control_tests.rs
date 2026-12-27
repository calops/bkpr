use super::*;
use bkpr_protocol::control::{ControlAction, ControlReply, resolve};

#[path = "binding_tests.rs"]
mod binding_tests;

struct ControlFixture {
    fixture: Fixture,
    pane: String,
    grant: CaptureGrant,
    peer: Peer,
    workspace: String,
    window: String,
    foreign: String,
}
impl ControlFixture {
    fn new() -> Self {
        Self::with_command(
            "printf 'READY\\346\\227\\245\\346\\234\\254\\n'; printf ready > control-ready; while IFS= read -r line; do printf '%s' \"$line\" > control-input; done",
        )
    }
    fn with_command(script: &str) -> Self {
        let fixture = Fixture::new();
        fixture
            .registry
            .configure_harnesses(&fixture.socket, &std::env::current_exe().unwrap())
            .unwrap();
        // A stable native executable blocked in shell builtins: no fork/exec
        // classifier races and no real provider, external account or HOME.
        let (pane, grant, peer) = seed_launch_command(&fixture, HarnessKind::Claude, script);
        await_file(&fixture.home.join("control-ready"));
        let (workspace, windows) = own_windows(&fixture.registry, std::slice::from_ref(&pane));
        let launch =
            fixture.registry.inner.captures.lock().unwrap().launches[&grant.launch_id].clone();
        fixture
            .registry
            .agent_register(&launch, &fixture.home)
            .unwrap();
        let foreign = fixture
            .registry
            .request(Request::new(Operation::WorkspaceCreate {
                name: Some("foreign-control".into()),
                initial: Some(control_spec(
                    &fixture.home,
                    "while IFS= read -r line; do :; done",
                )),
            }))
            .unwrap()
            .into_json()
            .unwrap()["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        Self {
            fixture,
            pane,
            grant,
            peer,
            workspace,
            window: windows[0].clone(),
            foreign,
        }
    }
    fn raw(&self, operation: Operation, scope: AgentScope) -> Result<Value> {
        control_request(
            &self.fixture.registry,
            &self.grant,
            &self.peer,
            operation,
            scope,
        )
    }
    fn call(&self, operation: &str, arguments: Value, scope: AgentScope) -> Result<Value> {
        let ControlAction::Native(operation) = resolve(operation, arguments)? else {
            bail!("test expected native operation")
        };
        self.raw(operation, scope)
    }
    fn batch(&self, expected_revision: u64, layout: SpawnLayoutNode, script: &str) -> Operation {
        Operation::PaneSpawn {
            workspace_id: Some(self.workspace.clone()),
            window_id: Some(self.window.clone()),
            expected_revision: Some(expected_revision),
            panes: vec![PaneSpawnEntry {
                reference: "new".into(),
                spec: control_spec(&self.fixture.home, script),
            }],
            layout: Some(layout),
        }
    }
    fn layout(&self) -> SpawnLayoutNode {
        SpawnLayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 500,
            first: Box::new(SpawnLayoutNode::Existing {
                pane_id: self.pane.clone(),
            }),
            second: Box::new(SpawnLayoutNode::New {
                reference: "new".into(),
            }),
        }
    }
}
fn control_spec(home: &Path, script: &str) -> PaneSpawnSpec {
    PaneSpawnSpec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: home.into(),
        home: home.into(),
        size: Size {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        },
        title: None,
        isolated_environment: true,
    }
}

fn assert_receipt_owner_revisions(registry: &Registry, receipt: &Value) {
    let snapshot = registry.snapshot().unwrap();
    let workspace = snapshot
        .workspaces
        .iter()
        .find(|workspace| Some(workspace.id.as_str()) == receipt["workspace_id"].as_str())
        .unwrap();
    let window = workspace
        .windows
        .iter()
        .find(|window| Some(window.id.as_str()) == receipt["window_id"].as_str())
        .unwrap();
    assert_eq!(receipt["workspace_revision"], workspace.revision);
    assert_eq!(receipt["window_revision"], window.revision);
}
fn control_request(
    registry: &Registry,
    grant: &CaptureGrant,
    peer: &Peer,
    operation: Operation,
    scope: AgentScope,
) -> Result<Value> {
    control_request_reply(
        registry,
        grant,
        peer,
        operation,
        scope,
        ControlReply::Receipt,
    )
}
fn control_request_reply(
    registry: &Registry,
    grant: &CaptureGrant,
    peer: &Peer,
    operation: Operation,
    scope: AgentScope,
    reply: ControlReply,
) -> Result<Value> {
    registry
        .request_authenticated(
            Request::new(Operation::Agent {
                launch_id: grant.launch_id.clone(),
                token: grant.token.clone(),
                guard: None,
                request: AgentRequest::Control {
                    request: Box::new(operation),
                    scope,
                    reply,
                },
            }),
            peer,
        )?
        .into_json()
}
fn human_view(f: &ControlFixture) -> String {
    f.fixture
        .registry
        .request(Request::new(Operation::Pane {
            pane_id: f.pane.clone(),
            request: PaneRequest::Attach {
                spec: ViewSpec {
                    size: Size {
                        cols: 91,
                        rows: 31,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    visible: true,
                    interactive: true,
                    input: true,
                    clipboard: true,
                    kitty_graphics: false,
                },
            },
        }))
        .unwrap()
        .into_json()
        .unwrap()["view_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn authenticated_control_returns_flat_scoped_ids_and_receipts_and_fences_foreign_ids() {
    let f = ControlFixture::new();
    let own = f
        .call("session.inspect", json!({}), AgentScope::Workspace)
        .unwrap();
    let own_items = own["items"].as_array().unwrap();
    assert_eq!(own_items.len(), 3);
    assert!(
        own_items
            .iter()
            .any(|item| item["pane_id"] == f.pane && item["kind"] == "pane")
    );
    assert!(
        own_items
            .iter()
            .all(|item| item["workspace_id"] == f.workspace)
    );
    assert!(
        own_items
            .iter()
            .all(|item| item.get("detail").is_none() && item.get("layout").is_none())
    );
    let all = f
        .call("session.inspect", json!({}), AgentScope::Session)
        .unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), 6);
    for (operation, arguments) in [
        (
            "pane.rename",
            json!({"pane_id":f.foreign,"title":"forbidden"}),
        ),
        ("pane.close", json!({"pane_id":f.foreign})),
        ("pane.read", json!({"pane_id":f.foreign})),
        (
            "input.text",
            json!({"pane_id":f.foreign,"text":"forbidden"}),
        ),
        ("workspace.create", json!({"name":"forbidden"})),
    ] {
        assert!(
            f.call(operation, arguments, AgentScope::Workspace).is_err(),
            "{operation}"
        );
    }
    assert!(
        f.raw(
            Operation::PaneSpawn {
                workspace_id: None,
                window_id: None,
                expected_revision: None,
                panes: vec![PaneSpawnEntry {
                    reference: "new".into(),
                    spec: control_spec(&f.fixture.home, "printf bad > forbidden-start")
                }],
                layout: None,
            },
            AgentScope::Workspace
        )
        .is_err()
    );
    let rename = f
        .call(
            "pane.rename",
            json!({"pane_id":f.pane,"title":"controlled"}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert!(rename.get("registry").is_none());
    assert_eq!(rename["pane_id"], f.pane);
    assert_eq!(rename["accepted"], true);
    assert_eq!(rename["workspace_id"], f.workspace);
    assert_eq!(rename["window_id"], f.window);
    assert_receipt_owner_revisions(&f.fixture.registry, &rename);
    f.call(
        "window.rename",
        json!({"workspace_id":rename["workspace_id"],
        "window_id":rename["window_id"],"expected_revision":rename["window_revision"],
        "name":"receipt-CAS"}),
        AgentScope::Workspace,
    )
    .unwrap();
    let renamed = f
        .call(
            "session.inspect",
            json!({"pane_id":f.pane,"detail":true}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(renamed["items"][0]["detail"]["title"], "controlled");
    let full = control_request_reply(
        &f.fixture.registry,
        &f.grant,
        &f.peer,
        Operation::PaneRename {
            pane_id: f.pane.clone(),
            title: "full".into(),
        },
        AgentScope::Workspace,
        ControlReply::Full,
    )
    .unwrap();
    assert_eq!(full["registry"]["panes"].as_array().unwrap().len(), 1);
    assert_eq!(full["registry"]["panes"][0]["title"], "full");
    assert!(
        f.call("session.inspect", json!({}), AgentScope::Repository)
            .is_err()
    );
    for operation in [
        Operation::SessionInfo,
        Operation::Shutdown,
        Operation::Wait {
            after: 0,
            wait_ms: 0,
        },
    ] {
        assert!(f.raw(operation, AgentScope::Session).is_err());
    }
    assert!(!f.fixture.home.join("forbidden-start").exists());
    assert!(f.fixture.snapshot(&f.foreign).views.is_empty());
}

#[test]
fn control_creation_and_close_receipts_keep_current_revision_owners_and_affected_ids() {
    let f = ControlFixture::new();
    let workspace_revision = f
        .fixture
        .registry
        .snapshot()
        .unwrap()
        .workspaces
        .iter()
        .find(|workspace| workspace.id == f.workspace)
        .unwrap()
        .revision;
    let created = f.call("window.create",json!({
        "workspace_id":f.workspace,"expected_revision":workspace_revision,
        "name":"receipt-window","spec":control_spec(&f.fixture.home,"while IFS= read -r line; do :; done")
    }),AgentScope::Workspace).unwrap();
    assert!(created.get("registry").is_none());
    assert_receipt_owner_revisions(&f.fixture.registry, &created);
    assert!(created["workspace_revision"].as_u64().unwrap() > workspace_revision);
    assert!(created["pane_id"].is_string());
    let closed = f
        .call(
            "window.close",
            json!({
                "workspace_id":f.workspace,"window_id":created["window_id"],"expected_revision":created["window_revision"]
            }),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(closed["window_id"], created["window_id"]);
    assert_eq!(closed["window_closed"], true);
    assert_eq!(closed["workspace_closed"], false);
    let current_workspace_revision = f
        .fixture
        .registry
        .snapshot()
        .unwrap()
        .workspaces
        .iter()
        .find(|workspace| workspace.id == f.workspace)
        .unwrap()
        .revision;
    assert_eq!(closed["workspace_revision"], current_workspace_revision);
    assert!(
        closed["closed_pane_ids"]
            .as_array()
            .unwrap()
            .contains(&created["pane_id"])
    );
    let created = f.call("workspace.create",json!({
        "name":"receipt-workspace","initial":control_spec(&f.fixture.home,"while IFS= read -r line; do :; done")
    }),AgentScope::Session).unwrap();
    assert_receipt_owner_revisions(&f.fixture.registry, &created);
    assert!(created["window_id"].is_string());
    let closed = f.call("workspace.close",json!({
        "workspace_id":created["workspace_id"],"expected_revision":created["workspace_revision"]
    }),AgentScope::Session).unwrap();
    assert_eq!(closed["workspace_closed"], true);
    assert!(
        closed["closed_pane_ids"]
            .as_array()
            .unwrap()
            .contains(&created["pane_id"])
    );
}

#[test]
fn authenticated_control_batch_checks_all_existing_refs_and_stale_revision_before_exec() {
    let f = ControlFixture::new();
    let before = f.fixture.registry.snapshot().unwrap().panes.len();
    let foreign = SpawnLayoutNode::Split {
        axis: Axis::Horizontal,
        ratio: 500,
        first: Box::new(f.layout()),
        second: Box::new(SpawnLayoutNode::Existing {
            pane_id: f.foreign.clone(),
        }),
    };
    assert!(
        f.raw(
            f.batch(1, foreign, "printf bad > forbidden-start"),
            AgentScope::Workspace
        )
        .is_err()
    );
    // Even session-wide authority does not make a foreign window's pane a valid
    // Existing node in this window. Native ownership remains authoritative.
    let foreign = SpawnLayoutNode::Split {
        axis: Axis::Horizontal,
        ratio: 500,
        first: Box::new(f.layout()),
        second: Box::new(SpawnLayoutNode::Existing {
            pane_id: f.foreign.clone(),
        }),
    };
    assert!(
        f.raw(
            f.batch(1, foreign, "printf bad > forbidden-start"),
            AgentScope::Session
        )
        .is_err()
    );
    f.call("window.rename", json!({"workspace_id":f.workspace,"window_id":f.window,"expected_revision":1,"name":"revision-two"}), AgentScope::Workspace).unwrap();
    let stale = f
        .raw(
            f.batch(1, f.layout(), "printf bad > forbidden-start"),
            AgentScope::Workspace,
        )
        .unwrap_err();
    assert!(stale.to_string().contains("stale"));
    assert!(!f.fixture.home.join("forbidden-start").exists());
    assert_eq!(f.fixture.registry.snapshot().unwrap().panes.len(), before);
    let mut operation = f.batch(
        2,
        f.layout(),
        "printf ready > batch-ready; while IFS= read -r line; do :; done",
    );
    if let Operation::PaneSpawn { panes, layout, .. } = &mut operation {
        panes.push(PaneSpawnEntry {
            reference: "second".into(),
            spec: control_spec(&f.fixture.home, "while IFS= read -r line; do :; done"),
        });
        *layout = Some(SpawnLayoutNode::Split {
            axis: Axis::Vertical,
            ratio: 500,
            first: Box::new(f.layout()),
            second: Box::new(SpawnLayoutNode::New {
                reference: "second".into(),
            }),
        });
    }
    let result = f.raw(operation, AgentScope::Workspace).unwrap();
    await_file(&f.fixture.home.join("batch-ready"));
    let created = result["created_panes"]["new"].as_str().unwrap();
    assert!(result.get("registry").is_none());
    assert_eq!(result["window_revision"], 3);
    assert_eq!(result["workspace_id"], f.workspace);
    assert_eq!(result["window_id"], f.window);
    let registry = f.fixture.registry.snapshot().unwrap();
    let window = registry
        .workspaces
        .iter()
        .find(|workspace| workspace.id == f.workspace)
        .unwrap()
        .windows
        .iter()
        .find(|window| window.id == f.window)
        .unwrap();
    assert_eq!(window.revision, 3);
    assert!(window.layout.as_ref().unwrap().contains(&f.pane));
    assert!(window.layout.as_ref().unwrap().contains(created));
    assert!(
        window
            .layout
            .as_ref()
            .unwrap()
            .contains(result["created_panes"]["second"].as_str().unwrap())
    );
}

#[test]
fn control_inspection_filters_before_paging_and_preserves_revision_owners() {
    let f = ControlFixture::new();
    let mut after = Value::Null;
    let mut items = Vec::new();
    loop {
        let page = f
            .call(
                "session.inspect",
                json!({"limit":1,"after":after}),
                AgentScope::Workspace,
            )
            .unwrap();
        assert!(page["items"].as_array().unwrap().len() <= 1);
        items.extend(page["items"].as_array().unwrap().iter().cloned());
        after = page["next_cursor"].clone();
        if !page["has_more"].as_bool().unwrap() {
            break;
        }
        // Unrelated transient/global revisions do not invalidate identity cursors.
        f.call(
            "pane.rename",
            json!({"pane_id":f.foreign,"title":"foreign-change"}),
            AgentScope::Session,
        )
        .unwrap();
    }
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|item| item["workspace_id"] == f.workspace));
    let window = f
        .call(
            "session.inspect",
            json!({"window_id":f.window,"limit":1}),
            AgentScope::Session,
        )
        .unwrap();
    assert_eq!(window["items"].as_array().unwrap().len(), 1);
    assert_eq!(window["items"][0]["workspace_id"], f.workspace);
    assert_eq!(window["items"][0]["window_id"], f.window);
    assert_eq!(
        window["items"][0]["workspace_revision"],
        items[0]["workspace_revision"]
    );
    assert_eq!(window["items"][0]["window_revision"], 1);
    f.call(
        "pane.rename",
        json!({"pane_id":f.pane,"title":"t".repeat(256)}),
        AgentScope::Workspace,
    )
    .unwrap();
    let compact = f
        .call(
            "session.inspect",
            json!({"pane_id":f.pane}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert!(serde_json::to_vec(&compact).unwrap().len() < 2048);
    assert!(compact["items"][0].get("title").is_none());
    let expanded = f
        .call(
            "session.inspect",
            json!({"pane_id":f.pane,"detail":true}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(
        expanded["items"][0]["detail"]["title"]
            .as_str()
            .unwrap()
            .len(),
        256
    );
}

#[test]
fn idle_live_terminal_continuations_survive_read_view_wakes_but_reject_real_output() {
    let rows = format!("{}\n", "日本".repeat(19)).repeat(20);
    let script = format!(
        "printf '%s' '{rows}'; printf 'END\\n'; printf ready > control-ready; while IFS= read -r line; do printf 'UPDATED\\n'; done"
    );
    let f = ControlFixture::with_command(&script);
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let whole = loop {
        let read = f
            .call(
                "pane.read",
                json!({"pane_id":f.pane,"max_bytes":16384}),
                AgentScope::Workspace,
            )
            .unwrap();
        if read["text"].as_str().unwrap().contains("END") {
            break read;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fixture output did not reach canonical viewport"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert!(whole["total_bytes"].as_u64().unwrap() > 2048);
    let revision = whole["revision"].clone();
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let page = f
            .call(
                "pane.read",
                json!({"pane_id":f.pane,"max_bytes":512,
            "offset":offset,"expected_revision":revision}),
                AgentScope::Workspace,
            )
            .unwrap();
        assert_eq!(page["revision"], revision);
        text.push_str(page["text"].as_str().unwrap());
        if page["complete"] == true {
            break;
        }
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > offset);
        offset = next;
        // Permit the temporary attach/detach resize wake to publish between
        // requests. An unchanged viewport must not invalidate its continuation.
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(text, whole["text"].as_str().unwrap());
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
    f.call(
        "input.text",
        json!({"pane_id":f.pane,"text":"update\n"}),
        AgentScope::Workspace,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        let read = f
            .call(
                "pane.inspect",
                json!({"pane_id":f.pane}),
                AgentScope::Workspace,
            )
            .unwrap();
        if read["revision"] != revision {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "real PTY output did not change terminal revision"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let stale = f
        .call(
            "pane.read",
            json!({"pane_id":f.pane,"offset":512,"expected_revision":revision}),
            AgentScope::Workspace,
        )
        .unwrap_err();
    assert!(stale.to_string().contains("stale terminal revision"));
}

#[test]
fn control_exact_id_hints_are_scoped_and_retired_membership_errors_are_explicit() {
    let f = ControlFixture::new();
    let error = f
        .call(
            "pane.read",
            json!({"pane_id":&f.pane[..8]}),
            AgentScope::Workspace,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains(&f.pane));
    assert!(!error.contains(&f.foreign));
    let error = f
        .call(
            "window.close",
            json!({"workspace_id":f.workspace,"window_id":&f.window[..8],"expected_revision":1}),
            AgentScope::Workspace,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains(&f.window));
    f.call(
        "pane.close",
        json!({"pane_id":f.foreign}),
        AgentScope::Session,
    )
    .unwrap();
    let error = f
        .call(
            "pane.read",
            json!({"pane_id":f.foreign}),
            AgentScope::Workspace,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("retired or unowned"));
    assert!(error.contains("session/all"));
    let normal = f
        .call(
            "session.inspect",
            json!({"pane_id":f.foreign}),
            AgentScope::Session,
        )
        .unwrap();
    assert!(normal["items"].as_array().unwrap().is_empty());
    let retained = f
        .call(
            "session.inspect",
            json!({"pane_id":f.foreign,"include_retired":true}),
            AgentScope::Session,
        )
        .unwrap();
    assert_eq!(retained["items"][0]["pane_id"], f.foreign);
    assert!(retained["items"][0]["workspace_id"].is_null());
    assert!(
        f.fixture
            .registry
            .snapshot()
            .unwrap()
            .panes
            .iter()
            .any(|pane| pane.id == f.foreign)
    );
}

#[test]
fn control_terminal_text_is_trimmed_utf8_pageable_and_revision_fenced() {
    let f = ControlFixture::new();
    let whole = f
        .call(
            "pane.read",
            json!({"pane_id":f.pane}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(whole["complete"], true);
    let text = whole["text"].as_str().unwrap();
    assert!(text.contains("READY日本"));
    assert!(text.split('\n').all(|row| !row.ends_with(' ')));
    let mut recovered = String::new();
    let mut offset = 0;
    loop {
        let page = f.call("pane.read",json!({"pane_id":f.pane,"max_bytes":4,"offset":offset,"expected_revision":whole["revision"]}),AgentScope::Workspace).unwrap();
        let part = page["text"].as_str().unwrap();
        assert!(part.len() <= 4);
        recovered.push_str(part);
        if page["complete"] == true {
            break;
        }
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > offset);
        offset = next;
    }
    assert_eq!(recovered, text);
    let tail = f
        .call(
            "pane.read",
            json!({"pane_id":f.pane,"tail_rows":1}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(
        tail["start_row"].as_u64().unwrap() + 1,
        tail["total_rows"].as_u64().unwrap()
    );
    assert_eq!(tail["text"], "");
    assert!(
        f.call(
            "pane.read",
            json!({"pane_id":f.pane,"offset":6,"expected_revision":whole["revision"]}),
            AgentScope::Workspace
        )
        .is_err()
    );
    let stale = f
        .call(
            "pane.read",
            json!({"pane_id":f.pane,"expected_revision":0}),
            AgentScope::Workspace,
        )
        .unwrap_err()
        .to_string();
    assert!(stale.contains("current_revision"));
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
}

#[test]
fn control_terminal_text_projection_pages_continue_inside_an_oversized_native_grapheme() {
    use bkpr_protocol::control::TerminalReadQuery;
    let f = ControlFixture::new();
    let expected = format!("Z{}end", "\u{301}".repeat(3000));
    let rows = {
        let pane = f.fixture.registry.inner.state.lock().unwrap().live[&f.pane].clone();
        let published = pane.shared.published.lock().unwrap();
        let mut cell = published.frame.as_ref().unwrap().rows[0].cells[0].clone();
        cell.text = expected.clone().into();
        cell.width = 1;
        vec![bkpr_protocol::Row { cells: vec![cell] }]
    };
    // Exercise the immutable typed-row consumer boundary, not a live published
    // frame that asynchronous native view wakes are entitled to replace.
    let mut recovered = String::new();
    let mut offset = 0;
    while offset < expected.len() {
        let query = TerminalReadQuery {
            offset: Some(offset),
            ..Default::default()
        };
        let (start_row, total_bytes, text) =
            crate::registry::control::viewport_text(&rows, &query).unwrap();
        assert_eq!(start_row, 0);
        assert_eq!(total_bytes, expected.len());
        assert!(!text.is_empty());
        assert!(text.len() <= 2048);
        recovered.push_str(&text);
        offset += text.len();
    }
    assert_eq!(recovered, expected);
}

#[test]
fn authenticated_control_read_input_use_private_views_without_changing_human_authority() {
    let f = ControlFixture::new();
    let human = human_view(&f);
    let before = f.fixture.snapshot(&f.pane);
    let input_log = f.fixture.home.join("control-input");
    let await_input = |expected: &[u8]| {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while fs::read(&input_log).ok().as_deref() != Some(expected) {
            assert!(
                std::time::Instant::now() < deadline,
                "native input was not recorded: expected {expected:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };
    for operation in ["pane.read", "pane.inspect"] {
        let result = f
            .call(operation, json!({"pane_id":f.pane}), AgentScope::Workspace)
            .unwrap();
        assert!(result.get("views").is_none());
        assert!(result.get("view_id").is_none());
        assert!(result.get("frame").is_none());
        assert!(result.get("images").is_none());
        if operation == "pane.read" {
            assert!(result["text"].is_string());
        } else {
            assert!(result["text"].is_null());
        }
    }
    let sent = f
        .call(
            "input.text",
            json!({"pane_id":f.pane,"text":"alpha"}),
            AgentScope::Workspace,
        )
        .unwrap();
    assert_eq!(sent["accepted"], true);
    assert_eq!(sent["semantics"], "queued_once_no_replay");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        let result = f
            .call(
                "pane.read",
                json!({"pane_id":f.pane}),
                AgentScope::Workspace,
            )
            .unwrap();
        if result["text"].as_str().unwrap().contains("alpha") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "input did not reach native terminal"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!input_log.exists(), "input.text appended Enter");
    f.call(
        "input.bytes",
        json!({"pane_id":f.pane,"data":[10]}),
        AgentScope::Workspace,
    )
    .unwrap();
    await_input(b"alpha");
    f.call(
        "input.paste",
        json!({"pane_id":f.pane,"text":"beta"}),
        AgentScope::Workspace,
    )
    .unwrap();
    f.call(
        "input.key",
        json!({"pane_id":f.pane,"event":{
            "key":"Enter","modifiers":0,"text":"","action":"Press","unshifted_codepoint":0
        }}),
        AgentScope::Workspace,
    )
    .unwrap();
    await_input(b"beta");
    assert!(
        f.raw(
            Operation::Pane {
                pane_id: f.pane.clone(),
                request: PaneRequest::Input {
                    view_id: human.clone(),
                    data: b"forbidden".to_vec()
                }
            },
            AgentScope::Workspace
        )
        .is_err()
    );
    assert!(
        f.raw(
            Operation::Pane {
                pane_id: f.pane.clone(),
                request: PaneRequest::Poll {
                    view_id: human,
                    after: 0,
                    frame_after: 0,
                    resources: Vec::new(),
                    snapshot_after: 0,
                    wait_ms: 0,
                    row_deltas: false,
                    scene_encoding: None
                }
            },
            AgentScope::Workspace
        )
        .is_err()
    );
    let after = f.fixture.snapshot(&f.pane);
    assert_eq!(before.views.len(), after.views.len());
    assert_eq!(before.views[0].id, after.views[0].id);
    assert_eq!(
        before
            .size_owner
            .as_ref()
            .map(|owner| (&owner.view_id, owner.size)),
        after
            .size_owner
            .as_ref()
            .map(|owner| (&owner.view_id, owner.size))
    );
    // Private control views remain transient even with many human views.
    for _ in 0..40 {
        human_view(&f);
    }
    let humans = f.fixture.snapshot(&f.pane);
    for operation in ["pane.read", "input.text"] {
        let arguments = if operation == "input.text" {
            json!({"pane_id":f.pane,"text":"many-views"})
        } else {
            json!({"pane_id":f.pane})
        };
        f.call(operation, arguments, AgentScope::Workspace).unwrap();
        let after = f.fixture.snapshot(&f.pane);
        assert_eq!(
            serde_json::to_value(&after.views).unwrap(),
            serde_json::to_value(&humans.views).unwrap()
        );
        assert_eq!(
            after
                .size_owner
                .as_ref()
                .map(|owner| (&owner.view_id, owner.size)),
            humans
                .size_owner
                .as_ref()
                .map(|owner| (&owner.view_id, owner.size))
        );
        assert_eq!(after.lifecycle, humans.lifecycle);
    }
}

#[test]
fn authenticated_control_revocation_during_reserved_spawn_prevents_exec_and_publication() {
    for terminate in [false, true] {
        let f = ControlFixture::new();
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
        *f.fixture.registry.inner.spawn_barrier.lock().unwrap() = Some(Arc::new(SpawnBarrier {
            entered,
            resume: Mutex::new(resume_rx),
        }));
        let registry = f.fixture.registry.clone();
        let grant = f.grant.clone();
        let peer = Peer {
            pid: f.peer.pid,
            uid: f.peer.uid,
            birth: f.peer.birth.clone(),
        };
        let operation = f.batch(1, f.layout(), "printf bad > forbidden-start");
        let worker = thread::spawn(move || {
            control_request(&registry, &grant, &peer, operation, AgentScope::Workspace)
        });
        let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
        let ended = if terminate {
            f.fixture
                .registry
                .request(Request::new(Operation::PaneTerminate {
                    pane_id: f.pane.clone(),
                }))
        } else {
            f.fixture.registry.request_authenticated(
                Request::new(Operation::HarnessEvent {
                    launch_id: f.grant.launch_id.clone(),
                    token: f.grant.token.clone(),
                    event: CaptureEvent::End,
                }),
                &f.peer,
            )
        };
        let _ = resume.send(());
        let result = worker.join().unwrap();
        blocked.unwrap();
        ended.unwrap();
        assert!(result.is_err());
        assert!(!f.fixture.home.join("forbidden-start").exists());
        let state = f.fixture.registry.inner.state.lock().unwrap();
        let counts = (
            state.record.registry.panes.len(),
            state.spawning,
            state.spawn_workspaces.len(),
        );
        drop(state);
        assert_eq!(counts, (2, 0, 0));
    }
}

#[test]
fn authenticated_control_observation_does_not_hold_the_registry_writer() {
    let f = ControlFixture::new();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *f.fixture
        .registry
        .inner
        .control_observe_barrier
        .lock()
        .unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let registry = f.fixture.registry.clone();
    let grant = f.grant.clone();
    let peer = Peer {
        pid: f.peer.pid,
        uid: f.peer.uid,
        birth: f.peer.birth.clone(),
    };
    let worker = thread::spawn(move || {
        control_request(
            &registry,
            &grant,
            &peer,
            Operation::ControlInspect {
                query: Default::default(),
            },
            AgentScope::Workspace,
        )
    });
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    let writer_available = f.fixture.registry.inner.transaction.try_lock().is_ok();
    // End must finish while process observation is still paused, not after the
    // observer or its sampler wait releases the session-wide writer.
    let ended = if writer_available {
        f.fixture.registry.request_authenticated(
            Request::new(Operation::HarnessEvent {
                launch_id: f.grant.launch_id.clone(),
                token: f.grant.token.clone(),
                event: CaptureEvent::End,
            }),
            &f.peer,
        )
    } else {
        Err(anyhow::anyhow!(
            "process observation held the registry writer"
        ))
    };
    let _ = resume.send(());
    let result = worker.join().unwrap();
    blocked.unwrap();
    assert!(writer_available);
    ended.unwrap();
    assert!(result.is_err());
}

#[test]
fn authenticated_control_rechecks_before_each_child_and_before_publication() {
    for terminate in [false, true] {
        for child_count in [1, 2] {
            let f = ControlFixture::new();
            let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
            let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
            let resume_rx = Mutex::new(resume_rx);
            let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = starts.clone();
            *f.fixture.registry.inner.spawn_started.lock().unwrap() = Some(Arc::new(move |_| {
                if observed.fetch_add(1, Ordering::AcqRel) == 0 {
                    let _ = entered.send(());
                    let _ = resume_rx.lock().unwrap().recv();
                }
            }));
            let first = PaneSpawnEntry {
                reference: "first".into(),
                spec: control_spec(
                    &f.fixture.home,
                    "printf ready > first-control-child; while IFS= read -r line; do :; done",
                ),
            };
            let mut panes = vec![first];
            let mut child_layout = SpawnLayoutNode::New {
                reference: "first".into(),
            };
            if child_count == 2 {
                panes.push(PaneSpawnEntry {
                    reference: "second".into(),
                    spec: control_spec(
                        &f.fixture.home,
                        "printf bad > forbidden-second-child; while IFS= read -r line; do :; done",
                    ),
                });
                child_layout = SpawnLayoutNode::Split {
                    axis: Axis::Vertical,
                    ratio: 500,
                    first: Box::new(child_layout),
                    second: Box::new(SpawnLayoutNode::New {
                        reference: "second".into(),
                    }),
                };
            }
            let operation = Operation::PaneSpawn {
                workspace_id: Some(f.workspace.clone()),
                window_id: Some(f.window.clone()),
                expected_revision: Some(1),
                panes,
                layout: Some(SpawnLayoutNode::Split {
                    axis: Axis::Horizontal,
                    ratio: 500,
                    first: Box::new(SpawnLayoutNode::Existing {
                        pane_id: f.pane.clone(),
                    }),
                    second: Box::new(child_layout),
                }),
            };
            let registry = f.fixture.registry.clone();
            let grant = f.grant.clone();
            let peer = Peer {
                pid: f.peer.pid,
                uid: f.peer.uid,
                birth: f.peer.birth.clone(),
            };
            let worker = thread::spawn(move || {
                control_request(&registry, &grant, &peer, operation, AgentScope::Workspace)
            });
            let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
            let first_marker = f.fixture.home.join("first-control-child");
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while blocked.is_ok() && !first_marker.exists() && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            let first_started = first_marker.exists();
            let ended = if terminate {
                f.fixture
                    .registry
                    .request(Request::new(Operation::PaneTerminate {
                        pane_id: f.pane.clone(),
                    }))
            } else {
                f.fixture.registry.request_authenticated(
                    Request::new(Operation::HarnessEvent {
                        launch_id: f.grant.launch_id.clone(),
                        token: f.grant.token.clone(),
                        event: CaptureEvent::End,
                    }),
                    &f.peer,
                )
            };
            let _ = resume.send(());
            let result = worker.join().unwrap();
            blocked.unwrap();
            ended.unwrap();
            assert!(
                first_started,
                "first child did not execute the boundary fixture"
            );
            assert!(result.is_err());
            assert_eq!(starts.load(Ordering::Acquire), 1);
            assert!(!f.fixture.home.join("forbidden-second-child").exists());
            let state = f.fixture.registry.inner.state.lock().unwrap();
            let counts = (
                state.record.registry.panes.len(),
                state.spawning,
                state.spawn_workspaces.len(),
            );
            drop(state);
            assert_eq!(counts, (2, 0, 0));
        }
    }
}

#[test]
fn managed_and_unmanaged_headless_requests_preserve_input_and_cleanup_receipts() {
    let f = ControlFixture::new();
    let (stream, _lifetime) = std::os::unix::net::UnixStream::pair().unwrap();
    let session = &f.fixture.registry.inner.session;
    let (lease, registered) = f
        .fixture
        .registry
        .register_client(
            &stream,
            &session.session_id,
            &session.daemon_id,
            &session.session_instance_id,
        )
        .unwrap();
    let authority: ClientAuthority = serde_json::from_value(registered["client"].clone()).unwrap();
    f.fixture
        .registry
        .client_request(
            authority.clone(),
            Operation::ClientActivate {
                detach_others: false,
                agent_socket: None,
                widgets: false,
            },
            &stream,
            Default::default(),
        )
        .unwrap();
    for name in [
        "pane.read",
        "input.text",
        "input.paste",
        "input.bytes",
        "input.key",
    ] {
        let arguments = match name {
            "pane.read" => json!({"pane_id":f.pane}),
            "input.bytes" => json!({"pane_id":f.pane,"data":[120]}),
            "input.key" => json!({"pane_id":f.pane,"event":{
                "key":"Enter","modifiers":0,"text":"","action":"Press","unshifted_codepoint":0
            }}),
            _ => json!({"pane_id":f.pane,"text":"managed"}),
        };
        let ControlAction::Native(operation) = resolve(name, arguments).unwrap() else {
            panic!("test expected native operation");
        };
        let result = f
            .fixture
            .registry
            .client_request(authority.clone(), operation, &stream, Default::default())
            .unwrap()
            .into_json()
            .unwrap();
        if name == "pane.read" {
            assert!(result["text"].is_string());
        } else {
            assert_eq!(result["accepted"], true);
            assert!(result["write_id"].is_u64());
        }
        assert!(f.fixture.snapshot(&f.pane).views.is_empty());
    }
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
    // Hold a successful receipt before cleanup to observe ownership, then retire
    // its client. Cleanup must be idempotent and must not erase the write ID.
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *f.fixture
        .registry
        .inner
        .control_cleanup_barrier
        .lock()
        .unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let registry = f.fixture.registry.clone();
    let worker_stream = stream.try_clone().unwrap();
    let worker_authority = authority.clone();
    let ControlAction::Native(operation) = resolve(
        "input.text",
        json!({"pane_id":f.pane,"text":"accepted-managed"}),
    )
    .unwrap() else {
        panic!("test expected native operation");
    };
    let worker = thread::spawn(move || {
        registry.client_request(
            worker_authority,
            operation,
            &worker_stream,
            Default::default(),
        )
    });
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    let pane = f.fixture.registry.inner.state.lock().unwrap().live[&f.pane].clone();
    let owners = pane
        .shared
        .authority
        .lock()
        .unwrap()
        .views
        .values()
        .map(|view| view.client.as_ref().map(|client| client.id.clone()))
        .collect::<Vec<_>>();
    f.fixture
        .registry
        .detach_client(&lease, "headless receipt test");
    let _ = resume.send(());
    let receipt = worker.join().unwrap();
    blocked.unwrap();
    assert_eq!(owners, vec![Some(lease.id.clone())]);
    let receipt = receipt.unwrap().into_json().unwrap();
    assert_eq!(receipt["accepted"], true);
    assert!(receipt["write_id"].is_u64());
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
    let ControlAction::Native(read) = resolve("pane.read", json!({"pane_id":f.pane})).unwrap()
    else {
        panic!("test expected native operation");
    };
    assert!(f.fixture.registry.request(Request::new(read)).is_ok());
    let ControlAction::Native(input) =
        resolve("input.text", json!({"pane_id":f.pane,"text":"raw-cli"})).unwrap()
    else {
        panic!("test expected native operation");
    };
    let sent = f
        .fixture
        .registry
        .request(Request::new(input))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(sent["accepted"], true);
    assert!(sent["write_id"].is_u64());
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
}

#[test]
fn accepted_control_input_keeps_its_receipt_when_temporary_view_expires_before_cleanup() {
    let f = ControlFixture::new();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *f.fixture
        .registry
        .inner
        .control_cleanup_barrier
        .lock()
        .unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let registry = f.fixture.registry.clone();
    let grant = f.grant.clone();
    let peer = Peer {
        pid: f.peer.pid,
        uid: f.peer.uid,
        birth: f.peer.birth.clone(),
    };
    let ControlAction::Native(operation) = resolve(
        "input.text",
        json!({"pane_id":f.pane,"text":"accepted-before-expiry"}),
    )
    .unwrap() else {
        panic!("test expected native operation");
    };
    let worker = thread::spawn(move || {
        control_request(&registry, &grant, &peer, operation, AgentScope::Workspace)
    });
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    let pane = f.fixture.registry.inner.state.lock().unwrap().live[&f.pane].clone();
    let before = pane.shared.authority.lock().unwrap().views.len();
    let expiry = std::time::Instant::now() + Duration::from_secs(11);
    let expired = pane.shared.authority.lock().unwrap().expire(expiry);
    let _ = resume.send(());
    let result = worker.join().unwrap();
    blocked.unwrap();
    assert_eq!(before, 1);
    assert_eq!(expired.len(), 1);
    let result = result.unwrap();
    assert_eq!(result["accepted"], true);
    assert_eq!(result["semantics"], "queued_once_no_replay");
    assert!(result["write_id"].is_u64());
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
}

#[test]
fn queued_managed_headless_key_loses_its_client_grant_on_takeover() {
    let f = ControlFixture::new();
    let human = human_view(&f);
    let (stream, _lifetime) = std::os::unix::net::UnixStream::pair().unwrap();
    let session = &f.fixture.registry.inner.session;
    let (lease, registered) = f
        .fixture
        .registry
        .register_client(
            &stream,
            &session.session_id,
            &session.daemon_id,
            &session.session_instance_id,
        )
        .unwrap();
    let authority: ClientAuthority = serde_json::from_value(registered["client"].clone()).unwrap();
    f.fixture
        .registry
        .client_request(
            authority.clone(),
            Operation::ClientActivate {
                detach_others: false,
                agent_socket: None,
                widgets: false,
            },
            &stream,
            Default::default(),
        )
        .unwrap();
    let pane = f.fixture.registry.inner.state.lock().unwrap().live[&f.pane].clone();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *pane.shared.resize_barrier.lock().unwrap() = Some(Arc::new(crate::ResizeBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let updated = f.fixture.registry.request(Request::new(Operation::Pane {
        pane_id: f.pane.clone(),
        request: PaneRequest::Update {
            view_id: human.clone(),
            spec: ViewSpec {
                size: Size {
                    cols: 120,
                    rows: 31,
                    cell_width: 8,
                    cell_height: 16,
                },
                visible: true,
                interactive: true,
                input: true,
                clipboard: true,
                kitty_graphics: false,
            },
        },
    }));
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    let registry = f.fixture.registry.clone();
    let worker_stream = stream.try_clone().unwrap();
    let ControlAction::Native(operation) = resolve(
        "input.key",
        json!({"pane_id":f.pane,"event":{
            "key":"Enter","modifiers":0,"text":"","action":"Press","unshifted_codepoint":0
        }}),
    )
    .unwrap() else {
        panic!("test expected native operation");
    };
    let worker = thread::spawn(move || {
        registry.client_request(authority, operation, &worker_stream, Default::default())
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while pane.commands.is_empty() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let queued = !pane.commands.is_empty();
    let temporary_owned = pane
        .shared
        .authority
        .lock()
        .unwrap()
        .views
        .values()
        .any(|view| {
            view.client
                .as_ref()
                .is_some_and(|client| client.id == lease.id)
        });
    let (new_stream, _new_lifetime) = std::os::unix::net::UnixStream::pair().unwrap();
    let (_new_lease, registered) = f
        .fixture
        .registry
        .register_client(
            &new_stream,
            &session.session_id,
            &session.daemon_id,
            &session.session_instance_id,
        )
        .unwrap();
    let new_authority: ClientAuthority =
        serde_json::from_value(registered["client"].clone()).unwrap();
    let takeover = f.fixture.registry.client_request(
        new_authority,
        Operation::ClientActivate {
            detach_others: true,
            agent_socket: None,
            widgets: false,
        },
        &new_stream,
        Default::default(),
    );
    let _ = resume.send(());
    let result = worker.join().unwrap();
    updated.unwrap();
    blocked.unwrap();
    takeover.unwrap();
    assert!(
        queued,
        "headless key never reached the blocked native queue"
    );
    assert!(
        temporary_owned,
        "temporary view lost its managed client owner"
    );
    assert!(!lease.is_active());
    assert!(result.is_err(), "revoked queued key was accepted");
    let remaining = f.fixture.snapshot(&f.pane).views;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, human);
    assert!(!f.fixture.home.join("control-input").exists());
}

#[test]
fn managed_headless_read_cannot_complete_after_client_detachment() {
    let f = ControlFixture::new();
    let (stream, _lifetime) = std::os::unix::net::UnixStream::pair().unwrap();
    let session = &f.fixture.registry.inner.session;
    let (lease, registered) = f
        .fixture
        .registry
        .register_client(
            &stream,
            &session.session_id,
            &session.daemon_id,
            &session.session_instance_id,
        )
        .unwrap();
    let authority: ClientAuthority = serde_json::from_value(registered["client"].clone()).unwrap();
    f.fixture
        .registry
        .client_request(
            authority.clone(),
            Operation::ClientActivate {
                detach_others: false,
                agent_socket: None,
                widgets: false,
            },
            &stream,
            Default::default(),
        )
        .unwrap();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *f.fixture
        .registry
        .inner
        .control_cleanup_barrier
        .lock()
        .unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let registry = f.fixture.registry.clone();
    let worker_stream = stream.try_clone().unwrap();
    let ControlAction::Native(operation) = resolve("pane.read", json!({"pane_id":f.pane})).unwrap()
    else {
        panic!("test expected native operation");
    };
    let worker = thread::spawn(move || {
        registry.client_request(authority, operation, &worker_stream, Default::default())
    });
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    f.fixture
        .registry
        .detach_client(&lease, "headless read test");
    let _ = resume.send(());
    let result = worker.join().unwrap();
    blocked.unwrap();
    assert!(
        result.is_err(),
        "read completed with a retired client grant"
    );
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
}

#[test]
fn authenticated_end_revokes_control_before_automatic_intent_durability_finishes() {
    let f = ControlFixture::new();
    bind_native(
        &f.fixture.registry,
        &f.grant,
        &f.peer,
        "control-end-durability",
    )
    .unwrap();
    let launch =
        f.fixture.registry.inner.captures.lock().unwrap().launches[&f.grant.launch_id].clone();
    let lease = launch.control_lease().unwrap();
    let pane = f.fixture.registry.inner.state.lock().unwrap().live[&f.pane].clone();
    let automatic_before = f
        .fixture
        .registry
        .inner
        .state
        .lock()
        .unwrap()
        .record
        .automatic
        .contains_key(&f.pane);
    assert!(
        automatic_before,
        "fixture did not establish durable automatic intent"
    );
    assert!(lease.is_valid());
    let attached = pane
        .request_control(
            PaneRequest::Attach {
                spec: ViewSpec {
                    size: Size {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    visible: true,
                    interactive: false,
                    input: true,
                    clipboard: false,
                    kitty_graphics: false,
                },
            },
            &lease,
        )
        .unwrap()
        .into_json()
        .unwrap();
    let view_id = attached["view_id"].as_str().unwrap().to_owned();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *f.fixture.registry.inner.persist_barrier.lock().unwrap() = Some(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let registry = f.fixture.registry.clone();
    let grant = f.grant.clone();
    let peer = Peer {
        pid: f.peer.pid,
        uid: f.peer.uid,
        birth: f.peer.birth.clone(),
    };
    let ending = thread::spawn(move || {
        registry.request_authenticated(
            Request::new(Operation::HarnessEvent {
                launch_id: grant.launch_id,
                token: grant.token,
                event: CaptureEvent::End,
            }),
            &peer,
        )
    });
    let blocked = entered_rx.recv_timeout(Duration::from_secs(8));
    // End has reached the existing commit barrier, but its automatic-intent
    // removal has not published and Captures::event(End) has not run yet.
    let automatic_during = f
        .fixture
        .registry
        .inner
        .state
        .lock()
        .unwrap()
        .record
        .automatic
        .contains_key(&f.pane);
    let valid_during = lease.is_valid();
    let rejected = pane.request_control(
        PaneRequest::Input {
            view_id: view_id.clone(),
            data: b"forbidden-during-end-durability\n".to_vec(),
        },
        &lease,
    );
    // Owned cleanup is independent of the revoked source launch and of the
    // writer waiting for durable End. Always release/join before asserting.
    let detached = pane.request(PaneRequest::Detach { view_id });
    let _ = resume.send(());
    let ended = ending.join().unwrap();
    blocked.unwrap();
    ended.unwrap();
    detached.unwrap();
    assert!(
        automatic_during,
        "End was not paused before durable publication"
    );
    assert!(
        !valid_during,
        "End left control authority live while waiting for durability"
    );
    assert!(
        rejected.is_err(),
        "input was admitted while End awaited durability"
    );
    assert!(!f.fixture.home.join("control-input").exists());
    assert!(f.fixture.snapshot(&f.pane).views.is_empty());
    let automatic_after = f
        .fixture
        .registry
        .inner
        .state
        .lock()
        .unwrap()
        .record
        .automatic
        .contains_key(&f.pane);
    assert!(!automatic_after);
}

#[test]
fn whoami_reports_widgets_only_while_a_client_that_shows_them_is_attached() {
    let f = ControlFixture::new();
    let registry = &f.fixture.registry;
    let widgets = || {
        registry
            .request_authenticated_cancellable(
                Request::new(Operation::Agent {
                    launch_id: f.grant.launch_id.clone(),
                    token: f.grant.token.clone(),
                    guard: None,
                    request: AgentRequest::Whoami { detail: false },
                }),
                &f.peer,
                &|| true,
                Default::default(),
            )
            .unwrap()
            .into_json()
            .unwrap()
            .get("widgets")
            .cloned()
    };
    let attach = || {
        let session = registry.session_info();
        let (stream, peer) = UnixStream::pair().unwrap();
        let (_, registered) = registry
            .register_client(
                &stream,
                &session.session_id,
                &session.daemon_id,
                &session.session_instance_id,
            )
            .unwrap();
        let authority: ClientAuthority =
            serde_json::from_value(registered["client"].clone()).unwrap();
        (authority, stream, peer)
    };
    let report = |(authority, stream, _): &(ClientAuthority, UnixStream, UnixStream), widgets| {
        let activate = Operation::ClientActivate {
            detach_others: false,
            agent_socket: None,
            widgets,
        };
        registry
            .client_request(authority.clone(), activate, stream, Default::default())
            .unwrap();
    };
    assert_eq!(widgets(), None);
    // Nobody opens a pane here: a client may show only the chat.
    let (plain, fancy) = (attach(), attach());
    report(&plain, false);
    report(&fancy, false);
    assert_eq!(widgets(), None, "older and plain clients");
    report(&fancy, true);
    assert_eq!(widgets(), Some(true.into()));
    report(&plain, false);
    assert_eq!(widgets(), Some(true.into()), "another client's answer");
    report(&fancy, false);
    assert_eq!(widgets(), None, "taken back");
    report(&fancy, true);
    drop(fancy.2);
    assert_eq!(widgets(), None, "connection lost");
    let fancy = attach();
    report(&fancy, true);
    assert_eq!(widgets(), Some(true.into()));
    let (authority, stream, _peer) = &fancy;
    registry
        .client_request(
            authority.clone(),
            Operation::ClientDetach,
            stream,
            Default::default(),
        )
        .unwrap();
    assert_eq!(widgets(), None, "detached");
}

#[test]
fn agents_locate_and_split_beside_the_workspace_chat_but_cannot_hide_move_or_close_it() {
    let f = ControlFixture::new();
    let registry = &f.fixture.registry;
    let support = wire::ReplySupport {
        chat_panes: true,
        ..Default::default()
    };
    let agent = |request| {
        registry
            .request_authenticated_cancellable(
                Request::new(Operation::Agent {
                    launch_id: f.grant.launch_id.clone(),
                    token: f.grant.token.clone(),
                    guard: None,
                    request,
                }),
                &f.peer,
                &|| true,
                support,
            )?
            .into_json()
    };
    let control = |operation: &str, arguments| {
        let ControlAction::Native(operation) = resolve(operation, arguments)? else {
            bail!("test expected native operation")
        };
        agent(AgentRequest::Control {
            request: Box::new(operation),
            scope: AgentScope::Workspace,
            reply: ControlReply::Receipt,
        })
    };
    registry
        .request(Request::new(Operation::ChatOpen {
            workspace_id: f.workspace.clone(),
            placement: ChatPlacement::Current,
        }))
        .unwrap();
    let whoami = agent(AgentRequest::Whoami { detail: false }).unwrap();
    let chat = &whoami["workspace_chat"];
    assert_eq!(chat["alone"], true);
    assert_eq!(chat["displayed"], true);
    let (pane, window) = (&chat["pane_id"], &chat["window_id"]);
    let inspected = control("session.inspect", json!({"pane_id": pane})).unwrap();
    assert_eq!(inspected["items"][0]["content"], "workspace_chat");
    assert_eq!(&inspected["items"][0]["window_id"], window);

    let spec = serde_json::to_value(control_spec(
        &f.fixture.home,
        "while IFS= read -r line; do :; done",
    ))
    .unwrap();
    let launch = |first: Value| {
        json!({
            "workspace_id": f.workspace, "window_id": window,
            "expected_revision": chat["window_revision"],
            "panes": [{"reference": "shown", "spec": spec}],
            "layout": first,
        })
    };
    let shown = json!({"kind": "new", "reference": "shown"});
    let replaced = control("pane.create", launch(shown.clone())).unwrap_err();
    assert!(
        replaced.to_string().contains("user authority"),
        "{replaced}"
    );
    let created = control(
        "pane.create",
        launch(json!({
            "kind": "split", "axis": "horizontal", "ratio": 500,
            "first": {"kind": "existing", "pane_id": pane}, "second": shown,
        })),
    )
    .unwrap();
    assert_eq!(&created["window_id"], window);
    let beside = agent(AgentRequest::Whoami { detail: false }).unwrap();
    assert_eq!(beside["workspace_chat"]["alone"], false);
    assert_eq!(beside["workspace_chat"]["displayed"], true);

    let revision = &created["window_revision"];
    for (operation, arguments) in [
        (
            "layout.set",
            json!({"workspace_id": f.workspace, "window_id": window, "expected_revision": revision,
                "layout": {"kind": "leaf", "pane_id": created["pane_id"]}}),
        ),
        (
            "window.close",
            json!({"workspace_id": f.workspace, "window_id": window, "expected_revision": revision}),
        ),
        ("pane.close", json!({"pane_id": pane})),
        ("pane.read", json!({"pane_id": pane})),
        ("input.text", json!({"pane_id": pane, "text": "x"})),
    ] {
        let error = control(operation, arguments).unwrap_err().to_string();
        assert!(error.contains("user authority"), "{operation}: {error}");
    }
    let error = agent(AgentRequest::Control {
        request: Box::new(Operation::ChatOpen {
            workspace_id: f.workspace.clone(),
            placement: ChatPlacement::Window,
        }),
        scope: AgentScope::Workspace,
        reply: ControlReply::Receipt,
    });
    assert!(error.is_err());
    let after = agent(AgentRequest::Whoami { detail: false }).unwrap();
    assert_eq!(after["workspace_chat"], beside["workspace_chat"]);
}
