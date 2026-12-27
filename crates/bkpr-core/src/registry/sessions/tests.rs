use super::*;
use std::{
    io::{BufRead, BufReader},
    thread,
    time::Instant,
};

fn wire(socket: &Path, operation: Operation) -> Value {
    wire_request(socket, Request::new(operation))
}
fn wire_request(socket: &Path, request: Request) -> Value {
    wire_request_with_codec(socket, request, &mut wire::Codec::new())
}
fn wire_request_with_codec(socket: &Path, request: Request, codec: &mut wire::Codec) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let version = request.version;
    let request = Request {
        version: PROTOCOL_VERSION,
        ..request
    };
    let mut frame =
        wire::encode_frame(wire::Kind::Request, codec.encode_request(&request).unwrap()).unwrap();
    frame[4..8].copy_from_slice(&version.to_le_bytes());
    stream.write_all(&frame).unwrap();
    let bytes = wire::read_frame(&mut stream, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
    serde_json::to_value(wire::decode_response(&bytes).unwrap()).unwrap()
}
fn eventually(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "client lifecycle did not converge"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
struct Server {
    registry: Registry,
    socket: PathBuf,
    worker: Option<thread::JoinHandle<Result<()>>>,
    _root: tempfile::TempDir,
}
impl Server {
    fn new(name: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let registry = Registry::open_named(&root.path().join("state"), name).unwrap();
        let socket = root.path().join("daemon.sock");
        let listener = crate::transport::bind(&socket).unwrap();
        let serving = registry.clone();
        let worker = thread::spawn(move || listener.serve(serving));
        Self {
            registry,
            socket,
            worker: Some(worker),
            _root: root,
        }
    }
    fn session(&self) -> SessionInfo {
        serde_json::from_value(
            wire(&self.socket, Operation::SessionInfo)["result"]["session"].clone(),
        )
        .unwrap()
    }
    fn register(&self) -> Client {
        Self::client_at_socket(&self.socket, self.session())
    }
    fn client_at_socket(socket: &Path, session: SessionInfo) -> Client {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = Request::new(Operation::ClientRegister {
            session_id: session.session_id,
            daemon_id: session.daemon_id,
            session_instance_id: session.session_instance_id,
        });
        wire::write_frame(
            &mut stream,
            wire::Kind::Request,
            wire::Codec::new().encode_request(&request).unwrap(),
        )
        .unwrap();
        let mut stream = BufReader::new(stream);
        let bytes =
            wire::read_frame(&mut stream, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
        let response = serde_json::to_value(wire::decode_response(&bytes).unwrap()).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        let authority = serde_json::from_value(response["result"]["client"].clone()).unwrap();
        Client { stream, authority }
    }
    fn managed(&self, client: &Client, request: Operation) -> Value {
        wire(
            &self.socket,
            Operation::Client {
                authority: client.authority.clone(),
                request: Box::new(request),
            },
        )
    }
    fn activate(&self, client: &Client, detach_others: bool) -> Value {
        self.managed(
            client,
            Operation::ClientActivate {
                detach_others,
                agent_socket: None,
                widgets: false,
            },
        )
    }
    fn live(&self, client: &Client) -> bool {
        self.registry
            .inner
            .clients
            .lock()
            .unwrap()
            .contains_key(&client.authority.client_id)
    }
    fn spawn(&self) -> String {
        let home = self._root.path().join("home");
        let response = wire(
            &self.socket,
            Operation::PaneSpawn {
                workspace_id: None,
                window_id: None,
                expected_revision: None,
                panes: vec![PaneSpawnEntry {
                    reference: "pane".into(),
                    spec: PaneSpawnSpec {
                        argv: vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()],
                        cwd: home.clone(),
                        home,
                        isolated_environment: true,
                        title: Some("owned".into()),
                        size: spec().size,
                    },
                }],
                layout: None,
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        response["result"]["pane_id"].as_str().unwrap().to_owned()
    }
    fn attach(&self, client: &Client, pane_id: &str) -> String {
        let result = self.managed(
            client,
            Operation::Pane {
                pane_id: pane_id.into(),
                request: PaneRequest::Attach { spec: spec() },
            },
        );
        assert_eq!(result["ok"], true, "{result}");
        result["result"]["view_id"].as_str().unwrap().to_owned()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = wire(&self.socket, Operation::Shutdown);
            let _ = worker.join().unwrap();
        }
    }
}
struct Client {
    stream: BufReader<UnixStream>,
    authority: ClientAuthority,
}
impl Client {
    fn event(&mut self) -> ClientEvent {
        let bytes = wire::read_frame(
            &mut self.stream,
            wire::Kind::ClientEvent,
            wire::MAX_RESPONSE,
        )
        .unwrap();
        wire::decode_client_event(&bytes).unwrap()
    }
}
fn spec() -> ViewSpec {
    ViewSpec {
        size: Size {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        },
        visible: true,
        interactive: true,
        input: true,
        clipboard: true,
        kitty_graphics: false,
    }
}

#[test]
fn graphical_replacement_confirmation_cannot_follow_a_focus_handoff() {
    use crate::authority::{Authority, next_activity};

    let server = Server::new("launch-focus");
    let first = server.register();
    let second = server.register();
    assert_eq!(server.activate(&first, false)["ok"], true);
    assert_eq!(server.activate(&second, false)["ok"], true);
    let lease = |client: &Client| {
        server.registry.inner.clients.lock().unwrap()[&client.authority.client_id].clone()
    };
    let mut authority = Authority::default();
    let mut terminal = spec();
    terminal.kitty_graphics = true;
    let a = authority
        .attach_at(terminal.clone(), Some(lease(&first)), next_activity())
        .unwrap();
    let b = authority
        .attach_at(terminal.clone(), Some(lease(&second)), next_activity())
        .unwrap();
    authority.set_terminal_focus(Some(&a), next_activity());
    let original = authority.terminal_focus().unwrap();
    assert!(authority.matches_terminal_focus(&original));

    authority.update(&a, spec(), None).unwrap();
    assert!(authority.terminal_focus().is_none());
    authority.update(&a, terminal, None).unwrap();
    assert!(authority.terminal_focus().is_none());
    assert!(!authority.matches_terminal_focus(&original));

    authority.set_terminal_focus(Some(&a), next_activity());
    let reconfirmed = authority.terminal_focus().unwrap();
    authority.set_terminal_focus(Some(&b), next_activity());
    assert!(!authority.matches_terminal_focus(&reconfirmed));
    assert!(Arc::ptr_eq(
        &authority.terminal_focus().unwrap().client,
        &lease(&second)
    ));
}

#[test]
fn delayed_terminal_projection_cannot_displace_a_newer_client() {
    let server = Server::new("deferred-terminal");
    let a = server.register();
    let b = server.register();
    assert_eq!(server.activate(&a, false)["ok"], true);
    assert_eq!(server.activate(&b, false)["ok"], true);
    let pane_id = server.spawn();
    let pane = server.registry.inner.state.lock().unwrap().live[&pane_id].clone();
    let send = |client, request| {
        let response = server.managed(
            client,
            Operation::Pane {
                pane_id: pane_id.clone(),
                request,
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        response["result"].clone()
    };
    let owners = || {
        let authority = pane.shared.authority.lock().unwrap();
        (
            authority.owner().map(|(id, _)| id.to_owned()),
            authority.terminal_focus().map(|focus| focus.view),
        )
    };
    let mut visible = spec();
    visible.kitty_graphics = true;
    let mut hidden = visible.clone();
    hidden.visible = false;
    hidden.interactive = false;
    hidden.clipboard = false;
    let delayed = send(
        &a,
        PaneRequest::AttachDeferred {
            spec: hidden.clone(),
        },
    )["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(owners(), (None, None));
    let current = send(
        &b,
        PaneRequest::Attach {
            spec: visible.clone(),
        },
    )["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    send(
        &b,
        PaneRequest::Focus {
            view_id: current.clone(),
            focused: true,
        },
    );

    send(
        &a,
        PaneRequest::Update {
            view_id: delayed.clone(),
            spec: visible.clone(),
        },
    );
    send(
        &a,
        PaneRequest::Focus {
            view_id: delayed.clone(),
            focused: true,
        },
    );
    let incumbent = (Some(current.clone()), Some(current));
    assert_eq!(owners(), incumbent);

    let passive = send(&a, PaneRequest::Attach { spec: hidden })["view_id"]
        .as_str()
        .unwrap()
        .to_owned();
    send(
        &a,
        PaneRequest::Update {
            view_id: passive,
            spec: visible.clone(),
        },
    );
    assert_eq!(owners(), incumbent);

    send(
        &a,
        PaneRequest::Activate {
            view_id: delayed.clone(),
            spec: visible,
        },
    );
    send(
        &a,
        PaneRequest::Focus {
            view_id: delayed.clone(),
            focused: true,
        },
    );
    assert_eq!(owners(), (Some(delayed.clone()), Some(delayed)));
}

#[test]
#[ignore = "private subprocess listener for the file receipt test"]
fn file_receipt_server() {
    let server = Server::new("file-receipts");
    println!("FILE_RECEIPT_SOCKET={}", server.socket.display());
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_line(&mut String::new()).unwrap();
}

#[test]
fn lost_file_finalize_and_post_replies_recover_one_attachment_and_one_message() {
    use bkpr_protocol::channels::{
        AttachmentFileSpec, ChannelPost, ChannelRequest, ChannelResponse,
    };
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "registry::sessions::tests::file_receipt_server",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let socket = loop {
        let mut line = String::new();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "receipt server exited"
        );
        if let Some(path) = line.trim().strip_prefix("FILE_RECEIPT_SOCKET=") {
            break PathBuf::from(path);
        }
    };
    let created = wire(
        &socket,
        Operation::WorkspaceCreate {
            name: None,
            initial: None,
        },
    );
    let workspace = created["result"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session =
        serde_json::from_value(wire(&socket, Operation::SessionInfo)["result"]["session"].clone())
            .unwrap();
    let client = Server::client_at_socket(&socket, session);
    let activated = wire(
        &socket,
        Operation::Client {
            authority: client.authority.clone(),
            request: Box::new(Operation::ClientActivate {
                detach_others: false,
                agent_socket: None,
                widgets: false,
            }),
        },
    );
    assert_eq!(activated["ok"], true, "{activated}");
    let open = |request| {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        wire::write_frame(
            &mut stream,
            wire::Kind::Request,
            wire::Codec::new()
                .encode_client_request(&client.authority, &Operation::Channels { request })
                .unwrap(),
        )
        .unwrap();
        stream
    };
    let receive = |stream: &mut UnixStream| {
        let bytes = wire::read_frame(stream, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
        let response = wire::decode_response(&bytes).unwrap();
        assert!(response.ok, "{:?}", response.error);
        response.result.unwrap()
    };
    let lose_receipt = |mut stream: UnixStream| {
        // The first header byte proves the server started its reply, but does
        // not tell the client whether the mutation succeeded.
        stream.read_exact(&mut [0]).unwrap();
    };
    let Payload::Channels(ChannelResponse::Listed { channels, .. }) =
        receive(&mut open(ChannelRequest::List {
            workspace_id: workspace,
            after: None,
            limit: 64,
        }))
    else {
        panic!("expected channels")
    };
    let channel = channels.into_iter().find(|c| c.name == "#desk").unwrap().id;
    let content = b"exact bytes";
    let mut upload = open(ChannelRequest::BeginFile {
        channel_id: channel.clone(),
        key: "lost-upload".into(),
        spec: AttachmentFileSpec {
            byte_len: content.len() as u64,
            display_name: "report.txt".into(),
            mime_type: "text/plain".into(),
            alt_text: None,
            download_only: false,
        },
    });
    assert!(matches!(receive(&mut upload), Payload::Control(value) if value["ready"] == true));
    bkpr_protocol::bulk::send(&mut &content[..], &mut upload, content.len() as u64, |_| {
        Ok(())
    })
    .unwrap();
    lose_receipt(upload);
    let Payload::Channels(ChannelResponse::AttachmentResolved { attachment }) =
        receive(&mut open(ChannelRequest::FileStatus {
            channel_id: channel.clone(),
            key: "lost-upload".into(),
        }))
    else {
        panic!("expected durable file status")
    };
    assert_eq!(
        fs::read(&attachment.file.as_ref().unwrap().host_path).unwrap(),
        content
    );
    let post = ChannelRequest::PostUser {
        channel_id: channel.clone(),
        bindings: Vec::new(),
        post: ChannelPost {
            attachment_spans: Vec::new(),
            idempotency_key: "lost-post".into(),
            text: "report".into(),
            intent: Default::default(),
            mentions: vec![],
            mention_spans: vec![],
            reply_to: None,
            attachments: vec![attachment.id.clone()],
            source: None,
            acknowledge_reply: false,
        },
    };
    lose_receipt(open(post.clone()));
    let Payload::Channels(ChannelResponse::Posted { message, .. }) = receive(&mut open(post))
    else {
        panic!("expected idempotent post receipt")
    };
    let Payload::Channels(ChannelResponse::History { messages, .. }) =
        receive(&mut open(ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            channel_id: channel,
            before: None,
            after: None,
            limit: 8,
            supports_file_attachments: true,
        }))
    else {
        panic!("expected history")
    };
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message, message);
    assert_eq!(messages[0].attachments, [attachment]);
    drop(client);
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn startup_defaults_are_authenticated_read_only_before_activation() {
    use std::os::unix::ffi::OsStringExt;
    let server = Server::new("startup-defaults");
    assert!(wire(&server.socket, Operation::SessionInfo)["result"]["spawn_defaults"].is_null());
    let defaults = SpawnDefaults {
        argv: vec!["/daemon/shell".into(), "-l".into()],
        cwd: std::ffi::OsString::from_vec(b"/absent/cwd-\xff".to_vec()).into(),
        home: std::ffi::OsString::from_vec(b"/absent/home-\xfe".to_vec()).into(),
        isolated_environment: true,
        shell: Some(std::ffi::OsString::from_vec(b"/owner/shell-\xfd".to_vec()).into()),
    };
    server
        .registry
        .configure_spawn_defaults(defaults.clone())
        .unwrap();
    assert!(
        server
            .registry
            .configure_spawn_defaults(defaults.clone())
            .is_err()
    );
    let client = server.register();
    let before = server.registry.snapshot().unwrap();
    let selected = server
        .registry
        .inner
        .ssh_agent_selected
        .lock()
        .unwrap()
        .clone();
    let response = server.managed(&client, Operation::SessionInfo);
    assert_eq!(response["ok"], true, "{response}");
    let decoded: SpawnDefaults =
        serde_json::from_value(response["result"]["spawn_defaults"].clone()).unwrap();
    assert_eq!(decoded, defaults);
    assert_eq!(
        response["result"],
        wire(&server.socket, Operation::SessionInfo)["result"]
    );
    for operation in [
        Operation::Inspect,
        Operation::WorkspaceCreate {
            name: None,
            initial: None,
        },
        Operation::Pane {
            pane_id: "unadmitted".into(),
            request: PaneRequest::Attach { spec: spec() },
        },
    ] {
        let refused = server.managed(&client, operation);
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(
            refused["error"].as_str().unwrap().contains("inactive"),
            "{refused}"
        );
    }
    assert_eq!(
        serde_json::to_value(server.registry.snapshot().unwrap()).unwrap(),
        serde_json::to_value(before).unwrap(),
    );
    assert_eq!(
        *server.registry.inner.ssh_agent_selected.lock().unwrap(),
        selected
    );
    {
        let clients = server.registry.inner.clients.lock().unwrap();
        assert_eq!(clients.len(), 1);
        let lease = &clients[&client.authority.client_id];
        assert!(!lease.activated.load(Ordering::Acquire));
        assert!(!lease.is_active());
        assert!(lease.agent_socket.get().is_none());
    }
    let mut forged = client.authority.clone();
    forged.token.push('x');
    let refused = wire(
        &server.socket,
        Operation::Client {
            authority: forged,
            request: Box::new(Operation::SessionInfo),
        },
    );
    assert_eq!(refused["ok"], false);
    let created = wire(
        &server.socket,
        Operation::WorkspaceCreate {
            name: Some("unrelated".into()),
            initial: Some(PaneSpawnSpec {
                argv: vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()],
                cwd: server._root.path().to_owned(),
                home: server._root.path().to_owned(),
                isolated_environment: false,
                title: Some("layout fixture".into()),
                size: spec().size,
            }),
        },
    );
    assert_eq!(created["ok"], true, "{created}");
    let snapshot = server.registry.snapshot().unwrap();
    let workspace = &snapshot.workspaces[0];
    let updated = wire(
        &server.socket,
        Operation::LayoutUpdate {
            workspace_id: workspace.id.clone(),
            window_id: workspace.windows[1].id.clone(),
            expected_revision: workspace.revision,
            layout: None,
        },
    );
    assert_eq!(updated["ok"], true, "{updated}");
    assert_eq!(
        server.managed(&client, Operation::SessionInfo)["result"],
        response["result"]
    );
    assert_eq!(server.activate(&client, false)["ok"], true);
    assert_eq!(
        server.managed(&client, Operation::SessionInfo)["result"],
        response["result"]
    );
    let authority = client.authority.clone();
    drop(client);
    eventually(|| {
        !server
            .registry
            .inner
            .clients
            .lock()
            .unwrap()
            .contains_key(&authority.client_id)
    });
    let refused = wire(
        &server.socket,
        Operation::Client {
            authority,
            request: Box::new(Operation::SessionInfo),
        },
    );
    assert_eq!(refused["ok"], false, "{refused}");
}

#[test]
fn registered_defaults_query_survives_real_persistence_poison() {
    let server = Server::new("defaults-poison");
    server
        .registry
        .configure_spawn_defaults(SpawnDefaults {
            argv: vec!["/daemon/shell".into()],
            cwd: "/daemon/cwd".into(),
            home: "/daemon/home".into(),
            isolated_environment: false,
            shell: None,
        })
        .unwrap();
    let client = server.register();
    let before = server.managed(&client, Operation::SessionInfo);
    assert_eq!(before["ok"], true, "{before}");
    let record = server.registry.inner.root.join("registry.json");
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    let poisoned = wire(
        &server.socket,
        Operation::WorkspaceCreate {
            name: Some("force persistence failure".into()),
            initial: None,
        },
    );
    assert_eq!(poisoned["ok"], false, "{poisoned}");
    assert!(server.registry.request_health().is_err());
    let after = server.managed(&client, Operation::SessionInfo);
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(after["result"], before["result"]);
    assert_eq!(server.managed(&client, Operation::Inspect)["ok"], false);
    assert_eq!(server.activate(&client, false)["ok"], false);
    let clients = server.registry.inner.clients.lock().unwrap();
    assert!(
        !clients[&client.authority.client_id]
            .activated
            .load(Ordering::Acquire)
    );
}

#[test]
fn invalid_startup_defaults_do_not_publish_or_consume_configuration() {
    let server = Server::new("invalid-defaults");
    let valid = SpawnDefaults {
        argv: vec!["shell".into()],
        cwd: "/nonexistent/cwd".into(),
        home: "/nonexistent/home".into(),
        isolated_environment: false,
        shell: Some("/owner/shell".into()),
    };
    let mut invalid = Vec::new();
    for argv in [
        vec![],
        vec!["".into()],
        vec!["x\0".into()],
        vec!["x".into(); 257],
        vec!["x".repeat(128 * 1024 + 1)],
    ] {
        invalid.push(SpawnDefaults {
            argv,
            ..valid.clone()
        });
    }
    for path in ["", "relative", "/nul\0"] {
        invalid.push(SpawnDefaults {
            cwd: path.into(),
            ..valid.clone()
        });
        invalid.push(SpawnDefaults {
            home: path.into(),
            ..valid.clone()
        });
    }
    for defaults in invalid {
        assert!(server.registry.configure_spawn_defaults(defaults).is_err());
        assert!(wire(&server.socket, Operation::SessionInfo)["result"]["spawn_defaults"].is_null());
    }
    server
        .registry
        .configure_spawn_defaults(valid.clone())
        .unwrap();
    let response = wire(&server.socket, Operation::SessionInfo);
    assert_eq!(
        serde_json::from_value::<SpawnDefaults>(response["result"]["spawn_defaults"].clone())
            .unwrap(),
        valid
    );
    let stored = fs::read(server.registry.inner.root.join("registry.json")).unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("nonexistent"));
}

fn native_poll(
    server: &Server,
    client: &Client,
    pane_id: &str,
    view_id: &str,
    encoding: &str,
) -> Response {
    let request = Request::new(Operation::Client {
        authority: client.authority.clone(),
        request: Box::new(Operation::Pane {
            pane_id: pane_id.into(),
            request: PaneRequest::Poll {
                view_id: view_id.into(),
                after: 0,
                frame_after: 0,
                resources: Vec::new(),
                snapshot_after: 0,
                wait_ms: 0,
                row_deltas: true,
                scene_encoding: Some(encoding.into()),
            },
        }),
    });
    let mut stream = UnixStream::connect(&server.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    wire::write_frame(
        &mut stream,
        wire::Kind::Request,
        wire::Codec::new().encode_request(&request).unwrap(),
    )
    .unwrap();
    let bytes = wire::read_frame(&mut stream, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
    wire::decode_response(&bytes).unwrap()
}

#[test]
fn managed_native_poll_delivers_binary_scene_through_dispatch_and_framing() {
    let server = Server::new("binary-scene");
    let client = server.register();
    assert_eq!(server.activate(&client, false)["ok"], true);
    let pane_id = server.spawn();
    let view_id = server.attach(&client, &pane_id);
    for encoding in ["planus_v1", bkpr_protocol::SOURCES_SCENE_ENCODING] {
        let response = native_poll(&server, &client, &pane_id, &view_id, encoding);
        assert!(response.ok, "{encoding}: {response:?}");
        let Payload::Pane(payload) = response.result.unwrap() else {
            panic!("native polling must preserve the pane payload discriminator");
        };
        assert_eq!(payload.metadata["pane_id"], pane_id);
        assert!(payload.metadata["frame"].is_null());
        assert!(payload.metadata.get("scene").is_none());
        let mut actual = None;
        let mut revision = 0;
        bkpr_protocol::scene_wire::decode(payload.scene.as_deref().unwrap())
            .unwrap()
            .apply(&mut revision, &mut actual)
            .unwrap();
        assert_eq!(revision, payload.metadata["revision"].as_u64().unwrap());
        assert_eq!(actual.unwrap().size, spec().size);
    }
    // The retired progressive encoding is no longer served.
    let response = native_poll(
        &server,
        &client,
        &pane_id,
        &view_id,
        "planus_v1_progressive",
    );
    assert!(!response.ok);
}

fn acknowledge_native_turn(pane: &crate::Pane, view_id: &str) {
    let (result, receive) = std::sync::mpsc::sync_channel(1);
    pane.commands
        .try_send(crate::Command {
            mutation: crate::Mutation::Focus(view_id.into(), None),
            client: None,
            control: None,
            result,
        })
        .unwrap_or_else(|_| panic!("fixture queue full"));
    receive
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap();
}

#[test]
fn exact_names_persist_logical_identity_but_never_daemon_birth() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let first = Registry::open_named(root.path(), "../日本 語").unwrap();
    let identity = first.inner.session.clone();
    assert!(
        Registry::open_named(root.path(), "../日本 語").is_err(),
        "exclusive root lease"
    );
    drop(first);
    assert!(Registry::open_named(root.path(), "../日本 語 ").is_err());
    let restarted = Registry::open_named(root.path(), "../日本 語").unwrap();
    assert_eq!(identity.name, restarted.inner.session.name);
    assert_eq!(identity.session_id, restarted.inner.session.session_id);
    assert_ne!(identity.daemon_id, restarted.inner.session.daemon_id);
    let other_root = tempfile::tempdir().unwrap();
    fs::set_permissions(other_root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let other = Registry::open_named(other_root.path(), "../日本 語").unwrap();
    assert_ne!(identity.session_id, other.inner.session.session_id);
    let stored = fs::read(root.path().join("session.json")).unwrap();
    assert!(
        !String::from_utf8(stored)
            .unwrap()
            .contains(&identity.daemon_id)
    );
}

#[test]
fn session_manifest_rejects_symlinks_insecure_permissions_and_malformed_identity() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let registry = Registry::open(root.path()).unwrap();
    drop(registry);
    let manifest = root.path().join("session.json");
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Registry::open(root.path()).is_err());
    fs::remove_file(&manifest).unwrap();
    std::os::unix::fs::symlink(root.path().join("absent"), &manifest).unwrap();
    assert!(Registry::open(root.path()).is_err());
    fs::remove_file(&manifest).unwrap();
    fs::write(
        &manifest,
        br#"{"version":1,"name":"bkpr","session_id":"not-a-uuid"}"#,
    )
    .unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Registry::open(root.path()).is_err());
}

#[test]
fn registration_is_not_activation_and_bad_handshakes_never_displace_clients() {
    let server = Server::new("name / ..");
    let first = server.register();
    assert_eq!(server.managed(&first, Operation::Inspect)["ok"], false);
    assert_eq!(server.activate(&first, false)["ok"], true);
    let session = server.session();
    for (session_id, daemon_id, session_instance_id, version) in [
        (
            "wrong".into(),
            session.daemon_id.clone(),
            session.session_instance_id.clone(),
            PROTOCOL_VERSION,
        ),
        (
            session.session_id.clone(),
            "wrong".into(),
            session.session_instance_id.clone(),
            PROTOCOL_VERSION,
        ),
        (
            session.session_id.clone(),
            session.daemon_id.clone(),
            "wrong".into(),
            PROTOCOL_VERSION,
        ),
        (
            session.session_id,
            session.daemon_id,
            session.session_instance_id,
            PROTOCOL_VERSION + 1,
        ),
    ] {
        assert_eq!(
            wire_request(
                &server.socket,
                Request {
                    version,
                    operation: Operation::ClientRegister {
                        session_id,
                        daemon_id,
                        session_instance_id,
                    }
                }
            )["ok"],
            false
        );
        assert!(server.live(&first));
    }
    let pending = server.register();
    assert!(server.live(&first));
    let mut forged = pending.authority.clone();
    forged.token = "0".repeat(64);
    assert_eq!(
        wire(
            &server.socket,
            Operation::Client {
                authority: forged,
                request: Box::new(Operation::ClientActivate {
                    detach_others: true,
                    agent_socket: None,
                    widgets: false,
                })
            }
        )["ok"],
        false
    );
    assert!(server.live(&first));
    assert_eq!(
        wire(
            &server.socket,
            Operation::ClientActivate {
                detach_others: true,
                agent_socket: None,
                widgets: false,
            }
        )["ok"],
        false
    );
    assert!(server.live(&first));
}

#[test]
fn takeover_retains_exact_new_client_and_repeated_activation_does_not_detach_later_arrivals() {
    let server = Server::new("first");
    let other = Server::new("second");
    let mut first = server.register();
    server.activate(&first, false);
    let second = server.register();
    server.activate(&second, false);
    let independent = other.register();
    other.activate(&independent, false);
    assert_eq!(
        server.activate(&second, true)["result"]["already_active"],
        true
    );
    assert!(server.live(&first), "takeover is not retroactively enabled");
    let newcomer = server.register();
    assert_eq!(
        server.activate(&newcomer, true)["result"]["already_active"],
        false
    );
    assert_eq!(first.event().reason, "takeover");
    assert!(!server.live(&first));
    assert!(!server.live(&second));
    assert!(server.live(&newcomer));
    assert!(other.live(&independent));
    let later = server.register();
    server.activate(&later, false);
    assert_eq!(
        server.activate(&newcomer, true)["result"]["already_active"],
        true
    );
    assert!(server.live(&later));
    assert_eq!(server.managed(&first, Operation::Inspect)["ok"], false);
    assert_eq!(other.managed(&newcomer, Operation::Inspect)["ok"], false);
}

#[test]
fn takeover_refuses_the_exact_attachment_before_publishing_its_detach_event() {
    use bkpr_protocol::{RequestAuthorityLoss, RequestFailure, channels::ChannelRequest};

    let server = Server::new("takeover-admission");
    let mut victim = server.register();
    assert_eq!(server.activate(&victim, false)["ok"], true);
    let winner = server.register();
    let lease = server.registry.inner.clients.lock().unwrap()[&victim.authority.client_id].clone();
    let mut codec = wire::Codec::new().with_authority_failures();
    let request = |authority| {
        Request::new(Operation::Client {
            authority,
            request: Box::new(Operation::Channels {
                request: ChannelRequest::List {
                    workspace_id: "fixture".into(),
                    after: None,
                    limit: 1,
                },
            }),
        })
    };
    let mut bad_token = victim.authority.clone();
    bad_token.token = "wrong-token".into();
    let rejected = wire_request_with_codec(&server.socket, request(bad_token), &mut codec);
    assert_eq!(rejected["ok"], false);
    assert!(rejected["failure"].is_null(), "{rejected}");

    let (typed, legacy, event_pending, takeover) = thread::scope(|scope| {
        let before_notification = lease.handshake.lock().unwrap();
        let takeover = scope.spawn(|| server.activate(&winner, true));
        eventually(|| !server.live(&victim));
        let typed = wire_request_with_codec(
            &server.socket,
            request(victim.authority.clone()),
            &mut codec,
        );
        let legacy = wire_request(&server.socket, request(victim.authority.clone()));
        let event_pending = !takeover.is_finished();
        drop(before_notification);
        (typed, legacy, event_pending, takeover.join().unwrap())
    });
    assert!(event_pending);
    assert_eq!(takeover["ok"], true);
    assert_eq!(victim.event().reason, "takeover");
    assert_eq!(typed["ok"], false);
    assert_eq!(
        typed["failure"],
        json!(RequestFailure::AuthorityChanged {
            reason: RequestAuthorityLoss::AttachmentRetired
        })
    );
    assert_eq!(legacy["ok"], false);
    assert!(legacy["failure"].is_null(), "{legacy}");
    assert_eq!(legacy["error"], typed["error"]);
    assert!(server.live(&winner));
}

#[test]
fn replacement_registration_refuses_stale_instance_only_with_typed_opt_in() {
    use bkpr_protocol::{RequestAuthorityLoss, RequestFailure};

    let server = Server::new("replacement-registration");
    let session = server.session();
    let request = || {
        Request::new(Operation::ClientRegister {
            session_id: session.session_id.clone(),
            daemon_id: session.daemon_id.clone(),
            session_instance_id: Uuid::new_v4().to_string(),
        })
    };
    let mut codec = wire::Codec::new().with_authority_failures();
    let typed = wire_request_with_codec(&server.socket, request(), &mut codec);
    assert_eq!(typed["ok"], false);
    assert_eq!(
        typed["failure"],
        json!(RequestFailure::AuthorityChanged {
            reason: RequestAuthorityLoss::SessionIdentityMismatch
        })
    );
    let legacy = wire_request(&server.socket, request());
    assert_eq!(legacy["ok"], false);
    assert!(legacy["failure"].is_null(), "{legacy}");
    assert_eq!(legacy["error"], typed["error"]);
    assert!(server.registry.inner.clients.lock().unwrap().is_empty());
}

#[test]
fn eof_and_explicit_detach_retire_only_attachment_and_release_admission() {
    let server = Server::new("eof");
    let first = server.register();
    server.activate(&first, false);
    let id = first.authority.client_id.clone();
    drop(first);
    eventually(|| {
        !server
            .registry
            .inner
            .clients
            .lock()
            .unwrap()
            .contains_key(&id)
    });
    let mut second = server.register();
    server.activate(&second, false);
    assert_eq!(server.managed(&second, Operation::ClientDetach)["ok"], true);
    assert_eq!(second.event().reason, "detached");
    assert!(!server.live(&second));
    assert_eq!(wire(&server.socket, Operation::Inspect)["ok"], true);
}

#[test]
fn managed_views_cannot_be_borrowed_by_admin_or_other_clients_and_takeover_never_terminates_panes()
{
    let server = Server::new("panes");
    let first = server.register();
    server.activate(&first, false);
    let pane_id = server.spawn();
    let view_id = server.attach(&first, &pane_id);
    let second = server.register();
    server.activate(&second, false);
    let stale = || Operation::Pane {
        pane_id: pane_id.clone(),
        request: PaneRequest::Input {
            view_id: view_id.clone(),
            data: b"not-authorized".to_vec(),
        },
    };
    assert_eq!(wire(&server.socket, stale())["ok"], false);
    assert_eq!(server.managed(&second, stale())["ok"], false);
    let newest = server.register();
    server.activate(&newest, true);
    assert_eq!(server.managed(&first, stale())["ok"], false);
    let snapshot = wire(
        &server.socket,
        Operation::Pane {
            pane_id: pane_id.clone(),
            request: PaneRequest::Inspect,
        },
    );
    assert_eq!(snapshot["result"]["lifecycle"], "running");
    assert!(snapshot["result"]["views"].as_array().unwrap().is_empty());
    assert_eq!(
        server.registry.snapshot().unwrap().panes[0].status,
        PaneStatus::Running
    );
    server.attach(&newest, &pane_id);
}

#[test]
fn many_clients_keep_independent_views_and_takeover_preserves_processes() {
    let server = Server::new("many-clients");
    let pane_id = server.spawn();
    let mut clients = (0..40).map(|_| server.register()).collect::<Vec<_>>();
    for client in &clients {
        assert_eq!(server.activate(client, false)["ok"], true);
        server.attach(client, &pane_id);
    }
    let inspect = || {
        wire(
            &server.socket,
            Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Inspect,
            },
        )
    };
    let snapshot = inspect();
    assert_eq!(snapshot["result"]["views"].as_array().unwrap().len(), 40);
    assert_eq!(server.registry.inner.clients.lock().unwrap().len(), 40);
    assert_eq!(wire(&server.socket, Operation::Inspect)["ok"], true);
    let detached = clients.pop().unwrap();
    assert_eq!(
        server.managed(&detached, Operation::ClientDetach)["ok"],
        true
    );
    assert_eq!(inspect()["result"]["views"].as_array().unwrap().len(), 39);
    drop(clients.pop());
    eventually(|| inspect()["result"]["views"].as_array().unwrap().len() == 38);
    let replacement = server.register();
    assert_eq!(server.activate(&replacement, true)["ok"], true);
    let snapshot = inspect();
    assert!(snapshot["result"]["views"].as_array().unwrap().is_empty());
    assert_eq!(snapshot["result"]["lifecycle"], "running");
    assert_eq!(server.registry.inner.clients.lock().unwrap().len(), 1);
    for client in &clients {
        assert_eq!(server.managed(client, Operation::Inspect)["ok"], false);
    }
    server.attach(&replacement, &pane_id);
    drop(clients);
    drop(replacement);
    eventually(|| server.registry.inner.clients.lock().unwrap().is_empty());
    eventually(|| inspect()["result"]["views"].as_array().unwrap().is_empty());
    assert_eq!(inspect()["result"]["lifecycle"], "running");
}

#[test]
fn queued_native_commands_lose_client_grant_but_accepted_releases_remain_cleanup() {
    let server = Server::new("queued");
    let client = server.register();
    server.activate(&client, false);
    let home = server._root.path().join("clipboard-home");
    let created = wire(&server.socket, Operation::PaneSpawn { workspace_id: None, window_id: None, expected_revision: None, panes: vec![PaneSpawnEntry { reference: "pane".into(), spec: PaneSpawnSpec {
        argv: vec!["/bin/sh".into(), "-c".into(),
            r"while [ ! -f query ]; do sleep 0.01; done; printf '\033]52;c;?\007'; exec sleep 60".into()],
        cwd: home.clone(), home: home.clone(), isolated_environment: true,
        title: Some("queued".into()), size: spec().size,
    } }], layout: None });
    assert_eq!(created["ok"], true, "{created}");
    let pane_id = created["result"]["pane_id"].as_str().unwrap();
    let view_id = server.attach(&client, pane_id);
    let pane = server.registry.inner.state.lock().unwrap().live[pane_id].clone();
    let lease = server.registry.inner.clients.lock().unwrap()[&client.authority.client_id].clone();
    let epoch = pane.shared.authority.lock().unwrap().views[&view_id].inspection_epoch;
    fs::write(home.join("query"), b"query").unwrap();
    eventually(|| pane.shared.clipboard.lock().unwrap().is_some());
    // Native feed is blocked in a real clipboard callback: these accepted
    // commands are definitely queued before takeover.
    let queued = |mutation| {
        let (result, receive) = std::sync::mpsc::sync_channel(1);
        pane.commands
            .try_send(crate::Command {
                mutation,
                client: Some(lease.clone()),
                control: None,
                result,
            })
            .unwrap_or_else(|_| panic!("fixture queue full"));
        receive
    };
    let input = queued(crate::Mutation::Raw(view_id.clone(), b"late".to_vec()));
    let selection = queued(crate::Mutation::CopySelection {
        view_id: view_id.clone(),
        inspection_epoch: epoch,
    });
    let release = queued(crate::Mutation::Focus(view_id.clone(), None));
    pane.shared.paste.lock().unwrap().origins.insert(
        10_000,
        crate::PasteOrigin {
            view_id: view_id.clone(),
            expires: Instant::now() + Duration::from_secs(30),
        },
    );
    let newcomer = server.register();
    assert_eq!(server.activate(&newcomer, true)["ok"], true);
    assert!(input.recv_timeout(Duration::from_secs(3)).unwrap().is_err());
    assert!(
        selection
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .is_err()
    );
    assert!(
        release
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .is_ok()
    );
    assert!(!lease.is_active());
    assert!(pane.shared.authority.lock().unwrap().views.is_empty());
    assert!(pane.shared.paste.lock().unwrap().origins.is_empty());
    assert!(pane.shared.clipboard.lock().unwrap().is_none());
    assert!(
        pane.command_for_client(crate::Mutation::Raw(view_id, b"late".to_vec()), Some(lease))
            .is_err()
    );
}

#[test]
fn registered_client_token_is_rejected_in_every_persisted_file_upload_field() {
    use bkpr_protocol::channels::{AttachmentFileSpec, ChannelId};

    let server = Server::new("file-token");
    let client = server.register();
    assert_eq!(server.activate(&client, false)["ok"], true);
    let lease = server.registry.inner.clients.lock().unwrap()[&client.authority.client_id].clone();
    let token = &client.authority.token;
    server
        .registry
        .with_file_client(&lease, &|| true, |access| {
            let channel = ChannelId("test-channel".into());
            let spec = AttachmentFileSpec {
                display_name: "document.bin".into(),
                mime_type: "application/octet-stream".into(),
                byte_len: 3,
                download_only: true,
                alt_text: None,
            };
            for (key, spec) in [
                (token.as_str(), spec.clone()),
                (
                    "file-key",
                    AttachmentFileSpec {
                        display_name: format!("{token}.bin"),
                        ..spec.clone()
                    },
                ),
                (
                    "file-key",
                    AttachmentFileSpec {
                        mime_type: format!("application/{token}"),
                        ..spec.clone()
                    },
                ),
                (
                    "file-key",
                    AttachmentFileSpec {
                        alt_text: Some(format!("copied {token}")),
                        ..spec
                    },
                ),
            ] {
                let error = access
                    .begin(&channel, key, spec)
                    .err()
                    .expect("upload would persist the active client credential");
                assert_eq!(
                    error.to_string(),
                    "channel attachment metadata contains a private capability"
                );
            }
            Ok(())
        })
        .unwrap();
}

#[test]
#[ignore = "subprocess-only client security fixture"]
fn foreign_client_fixture() {
    assert_eq!(std::env::var("BKPR_CLIENT_FIXTURE").unwrap(), "foreign");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let (socket, request): (PathBuf, Request) = serde_json::from_str(&line).unwrap();
    assert_eq!(wire_request(&socket, request)["ok"], false);
}

#[test]
fn copied_client_token_from_another_process_is_not_authority() {
    use std::process::{Command, Stdio};
    let server = Server::new("foreign");
    let client = server.register();
    server.activate(&client, false);
    let request = Request::new(Operation::Client {
        authority: client.authority.clone(),
        request: Box::new(Operation::Inspect),
    });
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "registry::sessions::tests::foreign_client_fixture",
            "--ignored",
        ])
        .env("BKPR_CLIENT_FIXTURE", "foreign")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    serde_json::to_writer(&mut input, &(&server.socket, request)).unwrap();
    input.write_all(b"\n").unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
    assert!(server.live(&client));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess-only client owner exit fixture"]
fn inherited_lifetime_fixture() {
    assert_eq!(std::env::var("BKPR_CLIENT_FIXTURE").unwrap(), "owner");
    let socket = PathBuf::from(std::env::var_os("BKPR_CLIENT_FIXTURE_SOCKET").unwrap());
    let session: SessionInfo =
        serde_json::from_value(wire(&socket, Operation::SessionInfo)["result"]["session"].clone())
            .unwrap();
    let mut stream = UnixStream::connect(&socket).unwrap();
    let request = Request::new(Operation::ClientRegister {
        session_id: session.session_id,
        daemon_id: session.daemon_id,
        session_instance_id: session.session_instance_id,
    });
    wire::write_frame(
        &mut stream,
        wire::Kind::Request,
        wire::Codec::new().encode_request(&request).unwrap(),
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let bytes = wire::read_frame(&mut reader, wire::Kind::Response, wire::MAX_RESPONSE).unwrap();
    let response = serde_json::to_value(wire::decode_response(&bytes).unwrap()).unwrap();
    let authority: ClientAuthority =
        serde_json::from_value(response["result"]["client"].clone()).unwrap();
    assert_eq!(
        wire(
            &socket,
            Operation::Client {
                authority,
                request: Box::new(Operation::ClientActivate {
                    detach_others: false,
                    agent_socket: None,
                    widgets: false,
                })
            }
        )["ok"],
        true
    );
    let holder = unsafe { libc::fork() };
    assert!(holder >= 0);
    if holder == 0 {
        // Only async-signal-safe syscalls in this forked test child. Its inherited
        // socket must not keep its exited original owner's attachment alive.
        unsafe {
            libc::close(libc::STDOUT_FILENO);
            libc::close(libc::STDERR_FILENO);
            libc::poll(std::ptr::null_mut(), 0, 60_000);
            libc::_exit(0);
        }
    }
    println!("CLIENT_HOLDER={holder}");
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_line(&mut String::new()).unwrap();
    drop(reader);
}

#[cfg(target_os = "linux")]
#[test]
fn owner_exit_revokes_even_when_a_fork_inherits_the_lifetime_socket() {
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        process::{Command, Stdio},
    };
    struct Holder(OwnedFd);
    impl Drop for Holder {
        fn drop(&mut self) {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }
    let server = Server::new("owner");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "registry::sessions::tests::inherited_lifetime_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env("BKPR_CLIENT_FIXTURE", "owner")
        .env("BKPR_CLIENT_FIXTURE_SOCKET", &server.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let holder_pid = loop {
        let mut line = String::new();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "owner fixture did not register"
        );
        if let Some(pid) = line.trim().strip_prefix("CLIENT_HOLDER=") {
            break pid.parse::<i32>().unwrap();
        }
    };
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, holder_pid, 0) } as i32;
    assert!(fd >= 0);
    let holder = Holder(unsafe { OwnedFd::from_raw_fd(fd) });
    let (request, _request_peer) = UnixStream::pair().unwrap();
    // Block the watcher from invalidating the lease to exercise the admission
    // check while the active flag and both descriptor lifetimes still hold.
    let clients = server.registry.inner.clients.lock().unwrap();
    assert_eq!(clients.len(), 1);
    let client = clients.values().next().unwrap();
    let connected = || crate::transport::lifetime_connected(&request);
    assert!(client.channel_connected(connected));
    child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(client.is_active());
    assert!(crate::transport::lifetime_connected(&client.lifetime));
    assert!(!client.channel_connected(connected));
    drop(clients);
    eventually(|| server.registry.inner.clients.lock().unwrap().is_empty());
    let mut poll = libc::pollfd {
        fd: holder.0.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut poll, 1, 0) },
        0,
        "forked descriptor holder must still be alive"
    );
}

#[test]
fn simultaneous_takeovers_have_one_exact_survivor_and_never_reactivate_a_retired_client() {
    let server = Server::new("race");
    let first = server.register();
    let second = server.register();
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let run = |authority: ClientAuthority| {
        let socket = server.socket.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            wire(
                &socket,
                Operation::Client {
                    authority,
                    request: Box::new(Operation::ClientActivate {
                        detach_others: true,
                        agent_socket: None,
                        widgets: false,
                    }),
                },
            )
        })
    };
    let a = run(first.authority.clone());
    let b = run(second.authority.clone());
    barrier.wait();
    let outcomes = [a.join().unwrap(), b.join().unwrap()];
    assert_eq!(
        outcomes.iter().filter(|value| value["ok"] == true).count(),
        1
    );
    assert_ne!(server.live(&first), server.live(&second));
    assert_eq!(server.registry.inner.clients.lock().unwrap().len(), 1);
}

#[test]
fn stopping_one_named_daemon_keeps_other_session_processes_and_attachments_alive() {
    let mut first = Server::new("first / ..");
    let other = Server::new("second / ..");
    let own_pane = first.spawn();
    let other_pane = other.spawn();
    let client = other.register();
    other.activate(&client, false);
    let view = other.attach(&client, &other_pane);
    let before = other.session();
    assert_eq!(wire(&first.socket, Operation::Shutdown)["ok"], true);
    first.worker.take().unwrap().join().unwrap().unwrap();
    eventually(|| {
        first.registry.inner.state.lock().unwrap().live[&own_pane]
            .shared
            .finished
            .load(Ordering::Acquire)
    });
    assert_eq!(other.session(), before);
    assert!(other.live(&client));
    assert_eq!(
        other.managed(
            &client,
            Operation::Pane {
                pane_id: other_pane,
                request: PaneRequest::Focus {
                    view_id: view,
                    focused: true
                },
            }
        )["ok"],
        true
    );
}

#[test]
fn takeover_retires_a_captured_sizing_lease_before_native_resize() {
    let server = Server::new("sizing");
    let client = server.register();
    server.activate(&client, false);
    let pane_id = server.spawn();
    let view_id = server.attach(&client, &pane_id);
    let pane = server.registry.inner.state.lock().unwrap().live[&pane_id].clone();
    let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
    *pane.shared.resize_barrier.lock().unwrap() = Some(Arc::new(crate::ResizeBarrier {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let mut changed = spec();
    changed.size.cols = 120;
    assert_eq!(
        server.managed(
            &client,
            Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Update {
                    view_id: view_id.clone(),
                    spec: changed
                },
            }
        )["ok"],
        true
    );
    assert_eq!(
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .cols,
        120
    );
    let newcomer = server.register();
    assert_eq!(server.activate(&newcomer, true)["ok"], true);
    resume.send(()).unwrap();
    acknowledge_native_turn(&pane, &view_id);
    let snapshot = wire(
        &server.socket,
        Operation::Pane {
            pane_id,
            request: PaneRequest::Inspect,
        },
    );
    assert_eq!(snapshot["result"]["frame"]["size"]["cols"], 80);
}

#[test]
fn expiry_driven_resize_cannot_outlive_its_managed_client_or_view() {
    for takeover in [false, true] {
        let server = Server::new("expiry sizing");
        let client = server.register();
        server.activate(&client, false);
        let pane_id = server.spawn();
        let view_id = server.attach(&client, &pane_id);
        let pane = server.registry.inner.state.lock().unwrap().live[&pane_id].clone();
        let mut managed = spec();
        managed.size.cols = 120;
        assert_eq!(
            server.managed(
                &client,
                Operation::Pane {
                    pane_id: pane_id.clone(),
                    request: PaneRequest::Update {
                        view_id: view_id.clone(),
                        spec: managed
                    },
                }
            )["ok"],
            true
        );
        eventually(|| {
            pane.request(PaneRequest::Inspect)
                .unwrap()
                .into_json()
                .unwrap()["frame"]["size"]["cols"]
                == 120
        });
        let anonymous = wire(
            &server.socket,
            Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Attach { spec: spec() },
            },
        )["result"]["view_id"]
            .as_str()
            .unwrap()
            .to_owned();
        eventually(|| {
            pane.request(PaneRequest::Inspect)
                .unwrap()
                .into_json()
                .unwrap()["frame"]["size"]["cols"]
                == 80
        });
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
        {
            let mut authority = pane.shared.authority.lock().unwrap();
            *pane.shared.resize_barrier.lock().unwrap() = Some(Arc::new(crate::ResizeBarrier {
                entered,
                resume: Mutex::new(resume_rx),
            }));
            authority.views.get_mut(&anonymous).unwrap().last_seen =
                Instant::now() - Duration::from_secs(60);
        }
        assert_eq!(
            entered_rx
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .cols,
            120
        );
        if takeover {
            let newcomer = server.register();
            assert_eq!(server.activate(&newcomer, true)["ok"], true);
        } else {
            assert_eq!(
                server.managed(
                    &client,
                    Operation::Pane {
                        pane_id: pane_id.clone(),
                        request: PaneRequest::Detach {
                            view_id: view_id.clone()
                        },
                    }
                )["ok"],
                true
            );
        }
        resume.send(()).unwrap();
        acknowledge_native_turn(&pane, &view_id);
        assert_eq!(
            pane.request(PaneRequest::Inspect)
                .unwrap()
                .into_json()
                .unwrap()["frame"]["size"]["cols"],
            80
        );
    }
}

#[test]
fn each_registry_injects_its_own_exact_session_identity_into_fresh_executions() {
    for name in ["first / 日本 語", "second .."] {
        let server = Server::new(name);
        let home = server._root.path().join("environment-home");
        server.registry.bootstrap(PaneSpawnSpec {
            argv: vec!["/bin/sh".into(), "-c".into(),
                "printf '%s\\n%s\\n' \"$BKPR_SESSION_ID\" \"$BKPR_SESSION_NAME\" >session-env; exec sleep 60".into()],
            cwd: home.clone(), home: home.clone(), isolated_environment: true,
            title: None, size: spec().size,
        }).unwrap();
        let expected = format!("{}\n{name}\n", server.session().session_id);
        eventually(|| {
            fs::read_to_string(home.join("session-env")).ok().as_deref() == Some(expected.as_str())
        });
    }
}

#[test]
fn managed_views_follow_the_client_lifetime_not_a_poll_heartbeat() {
    let server = Server::new("quiet");
    let client = server.register();
    server.activate(&client, false);
    let lease = server.registry.inner.clients.lock().unwrap()[&client.authority.client_id].clone();
    let mut authority = crate::authority::Authority::default();
    let view = authority
        .attach_at(
            spec(),
            Some(lease.clone()),
            crate::authority::next_activity(),
        )
        .unwrap();
    let now = Instant::now();
    authority.views.get_mut(&view).unwrap().last_seen = now - Duration::from_secs(60);
    assert!(authority.expire(now).is_empty());
    server.registry.detach_client(&lease, "detached");
    assert_eq!(authority.expire(now), vec![view]);
}

#[test]
fn shutdown_closes_registration_before_retiring_existing_lifetimes() {
    let server = Server::new("closing");
    let mut client = server.register();
    server.activate(&client, false);
    let session = server.session();
    // Direct backend shutdown keeps transport available to exercise rejected
    // admission, rather than relying on a listener connection refusal.
    server.registry.shutdown().unwrap();
    assert_eq!(client.event().reason, "shutdown");
    assert_eq!(
        wire(
            &server.socket,
            Operation::ClientRegister {
                session_id: session.session_id,
                daemon_id: session.daemon_id,
                session_instance_id: session.session_instance_id,
            }
        )["ok"],
        false
    );
    assert!(server.registry.inner.clients.lock().unwrap().is_empty());
}

#[test]
fn a_closed_pending_attachment_cannot_take_over_existing_clients() {
    let server = Server::new("failed-lifetime");
    let retained = server.register();
    server.activate(&retained, false);
    let pending = server.register();
    let authority = pending.authority.clone();
    // Match RegisteredClient::close: parallel fork fixtures may briefly inherit
    // the descriptor before exec, so close alone cannot guarantee peer EOF.
    pending
        .stream
        .get_ref()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    drop(pending);
    assert_eq!(
        wire(
            &server.socket,
            Operation::Client {
                authority,
                request: Box::new(Operation::ClientActivate {
                    detach_others: true,
                    agent_socket: None,
                    widgets: false,
                }),
            }
        )["ok"],
        false
    );
    assert!(server.live(&retained));
}

#[test]
fn forwarding_ignores_attachments_without_an_agent_offer() {
    use std::{io::Read, os::unix::net::UnixListener};
    let server = Server::new("forwarding");
    server
        .registry
        .configure_agent_forwarding(&server.socket)
        .unwrap();
    let bind_agent = |name| {
        let path = server._root.path().join(name);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        (path, listener)
    };
    let (first_path, first_listener) = bind_agent("upstream-first");
    let (second_path, second_listener) = bind_agent("upstream-second");
    let accept = |listener: &UnixListener| {
        let mut fd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(listener),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1);
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    let activate = |client: &Client, path: Option<PathBuf>| {
        let result = server.managed(
            client,
            Operation::ClientActivate {
                detach_others: false,
                agent_socket: path,
                widgets: false,
            },
        );
        assert_eq!(result["ok"], true, "{result}");
    };
    let detach = |client: &Client| {
        assert_eq!(server.managed(client, Operation::ClientDetach)["ok"], true);
    };
    let forwarding_path = server._root.path().join("daemon.sock.agent");
    let inode = fs::metadata(&forwarding_path).unwrap().ino();
    let connect = || {
        let stream = UnixStream::connect(&forwarding_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    let round_trip = |consumer: &mut UnixStream, upstream: &mut UnixStream| {
        let identities_request = [0, 0, 0, 1, 11];
        consumer.write_all(&identities_request).unwrap();
        let mut received = [0; 5];
        upstream.read_exact(&mut received).unwrap();
        assert_eq!(received, identities_request);
        let empty_identities = [0, 0, 0, 5, 12, 0, 0, 0, 0];
        upstream.write_all(&empty_identities).unwrap();
        let mut response = [0; 9];
        consumer.read_exact(&mut response).unwrap();
        assert_eq!(response, empty_identities);
    };
    let first = server.register();
    activate(&first, Some(first_path));
    let mut old = connect();
    let mut old_upstream = accept(&first_listener);
    round_trip(&mut old, &mut old_upstream);
    let second = server.register();
    activate(&second, Some(second_path));
    assert_eq!(old.read(&mut [0]).unwrap(), 0);

    let mut consumer = connect();
    let mut upstream = accept(&second_listener);
    round_trip(&mut consumer, &mut upstream);
    let no_agent = server.register();
    activate(&no_agent, None);
    round_trip(&mut consumer, &mut upstream);
    let mut fresh = connect();
    let mut fresh_upstream = accept(&second_listener);
    round_trip(&mut fresh, &mut fresh_upstream);
    detach(&no_agent);
    round_trip(&mut consumer, &mut upstream);
    round_trip(&mut fresh, &mut fresh_upstream);

    let no_agent = server.register();
    activate(&no_agent, None);
    detach(&second);
    assert_eq!(consumer.read(&mut [0]).unwrap(), 0);
    assert_eq!(fresh.read(&mut [0]).unwrap(), 0);
    let mut resumed = connect();
    let mut resumed_upstream = accept(&first_listener);
    round_trip(&mut resumed, &mut resumed_upstream);

    drop(first);
    assert_eq!(resumed.read(&mut [0]).unwrap(), 0);
    assert_eq!(fs::metadata(&forwarding_path).unwrap().ino(), inode);
    assert_eq!(connect().read(&mut [0]).unwrap(), 0);
}

#[test]
fn isolated_panes_do_not_gain_agent_credentials_after_client_activation() {
    let server = Server::new("isolated-agent");
    server
        .registry
        .configure_agent_forwarding(&server.socket)
        .unwrap();
    let upstream = server._root.path().join("upstream");
    let _listener = std::os::unix::net::UnixListener::bind(&upstream).unwrap();
    let client = server.register();
    let activated = server.managed(
        &client,
        Operation::ClientActivate {
            detach_others: false,
            agent_socket: Some(upstream),
            widgets: false,
        },
    );
    assert_eq!(activated["ok"], true, "{activated}");
    let output = server._root.path().join("environment");
    let home = server._root.path().join("isolated-home");
    let response = wire(
        &server.socket,
        Operation::PaneSpawn {
            workspace_id: None,
            window_id: None,
            expected_revision: None,
            panes: vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "printf '%s' \"${SSH_AUTH_SOCK-unset}\" > \"$1\"; exec sleep 60".into(),
                        "fixture".into(),
                        output.to_str().unwrap().into(),
                    ],
                    cwd: home.clone(),
                    home,
                    isolated_environment: true,
                    title: None,
                    size: spec().size,
                },
            }],
            layout: None,
        },
    );
    assert_eq!(response["ok"], true, "{response}");
    eventually(|| fs::read_to_string(&output).is_ok_and(|value| value == "unset"));
    assert_eq!(fs::read_to_string(output).unwrap(), "unset");
}

#[cfg(target_os = "linux")]
#[test]
fn pending_pane_read_keeps_shutdown_distinct_from_takeover_after_its_view_is_removed() {
    for shutdown in [false, true] {
        let server = Server::new("pending-read");
        let mut client = server.register();
        assert_eq!(server.activate(&client, false)["ok"], true);
        let replacement = (!shutdown).then(|| server.register());
        let pane_id = server.spawn();
        let view_id = server.attach(&client, &pane_id);
        let pane = server.registry.inner.state.lock().unwrap().live[&pane_id].clone();
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
        *pane.shared.snapshot_barrier.lock().unwrap() = Some(crate::SnapshotBarrier {
            entered,
            resume: resume_rx,
        });
        let socket = server.socket.clone();
        let authority = client.authority.clone();
        let reading_pane = pane_id.clone();
        let reading_view = view_id.clone();
        let reading = thread::spawn(move || {
            wire(
                &socket,
                Operation::Client {
                    authority,
                    request: Box::new(Operation::Pane {
                        pane_id: reading_pane,
                        request: PaneRequest::Poll {
                            view_id: reading_view,
                            after: 0,
                            frame_after: 0,
                            resources: Vec::new(),
                            snapshot_after: 0,
                            wait_ms: 0,
                            row_deltas: false,
                            scene_encoding: None,
                        },
                    }),
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if let Some(replacement) = &replacement {
            assert_eq!(server.activate(replacement, true)["ok"], true);
        } else {
            server.registry.shutdown().unwrap();
        }
        // Both lifetime transitions have retired the exact view before capture
        // resumes, so generic stale-view errors cannot decide shutdown semantics.
        let removed = !pane
            .shared
            .authority
            .lock()
            .unwrap()
            .views
            .contains_key(&view_id);
        resume.send(()).unwrap();
        let response: Response = serde_json::from_value(reading.join().unwrap()).unwrap();
        assert!(removed);
        assert!(!response.ok);
        assert!(response.result.is_none());
        assert!(response.error.is_some());
        assert_eq!(
            response.failure,
            if shutdown {
                Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::Unknown,
                })
            } else {
                None
            }
        );
        assert_eq!(
            client.event().reason,
            if shutdown { "shutdown" } else { "takeover" }
        );
        if let Some(replacement) = &replacement {
            assert_eq!(
                server.managed(
                    replacement,
                    Operation::Pane {
                        pane_id,
                        request: PaneRequest::Inspect,
                    }
                )["ok"],
                true
            );
        }
    }
}

#[test]
fn a_registered_client_needs_user_admission_to_change_the_chat() {
    let server = Server::new("chat-admission");
    let created = wire(
        &server.socket,
        Operation::WorkspaceCreate {
            name: None,
            initial: None,
        },
    );
    let workspace = created["result"]["workspace_id"].as_str().unwrap();
    // This client runs inside the daemon process, so it can't be the user.
    let client = server.register();
    assert_eq!(server.activate(&client, false)["ok"], true);
    let before = server.registry.snapshot().unwrap();
    let window = before.workspaces[0].windows[0].clone();
    for operation in [
        Operation::ChatOpen {
            workspace_id: workspace.into(),
            placement: ChatPlacement::Window,
        },
        Operation::PaneTerminate {
            pane_id: before.chat_panes[0].id.clone(),
        },
        Operation::WindowClose {
            workspace_id: workspace.into(),
            window_id: window.id.clone(),
            expected_revision: window.revision,
        },
        Operation::LayoutUpdate {
            workspace_id: workspace.into(),
            window_id: window.id.clone(),
            expected_revision: window.revision,
            layout: None,
        },
    ] {
        let refused = server.managed(&client, operation);
        assert_eq!(refused["ok"], false, "{refused}");
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains("daemon-owned processes"), "{error}");
    }
    let after = server.registry.snapshot().unwrap();
    assert_eq!(json!(after.workspaces), json!(before.workspaces));
    assert_eq!(json!(after.chat_panes), json!(before.chat_panes));
    let renamed = server.managed(
        &client,
        Operation::WindowRename {
            workspace_id: workspace.into(),
            window_id: window.id,
            expected_revision: window.revision,
            name: "Renamed".into(),
        },
    );
    assert_eq!(renamed["ok"], true, "{renamed}");
}
