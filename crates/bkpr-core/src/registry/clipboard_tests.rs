use super::*;

#[test]
fn non_sizing_clipboard_is_pane_scoped_and_wrong_client_cannot_answer() {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let home = fixture.home("clipboard");
    let mut first = spec(&home);
    first.argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        r"while [ ! -f query ]; do sleep 0.02; done; printf '\033]52;c;?\007'; exec sleep 60"
            .into(),
    ];
    let one = send(
        registry,
        Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: first,
            }],
            layout: None,
        },
    )["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let size_owner = view(registry, &one, 80);
    let owner = send(
        registry,
        Operation::Pane {
            pane_id: one.clone(),
            request: PaneRequest::Attach {
                spec: ViewSpec {
                    size: size(40),
                    visible: true,
                    interactive: false,
                    input: false,
                    clipboard: true,
                    kitty_graphics: false,
                },
            },
        },
    )["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        poll(registry, &one, &owner).size_owner.unwrap().view_id,
        size_owner
    );
    let two = spawn(registry, &fixture.home("unrelated"), None, None);
    let other = view(registry, &two, 90);
    fs::write(home.join("query"), b"query").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let pending = loop {
        if let Some(pending) = poll(registry, &one, &owner).clipboard {
            break pending;
        }
        assert!(
            Instant::now() < deadline,
            "clipboard request never became pending"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    // The exact owner must still be able to answer after unrelated work finishes.
    send(
        registry,
        Operation::Pane {
            pane_id: two.clone(),
            request: PaneRequest::Input {
                view_id: other.clone(),
                data: b"x\n".to_vec(),
            },
        },
    );
    create(registry, "while clipboard blocked");
    assert!(
        registry
            .request(Request::new(Operation::Pane {
                pane_id: one.clone(),
                request: PaneRequest::Clipboard {
                    view_id: other,
                    request_id: pending.request_id.clone(),
                    response: ClipboardResponse::denied(),
                }
            }))
            .is_err()
    );
    send(
        registry,
        Operation::Pane {
            pane_id: one.clone(),
            request: PaneRequest::Clipboard {
                view_id: owner,
                request_id: pending.request_id,
                response: ClipboardResponse::denied(),
            },
        },
    );
}
