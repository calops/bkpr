use super::*;
use crate::registry::sessions::ClientLease;
use bkpr_protocol::roles::{
    APPROVAL_TIMEOUT_MS, JoinApproval, RoleApproval, RoleEventKind, RoleGrant, RoleGrantId,
    RoleOrigin, RoleRequest, RoleResponse, WorkspaceRole,
};

const ROLE: WorkspaceRole = WorkspaceRole::Coordinator;

fn user(registry: &Registry, client: &ClientLease, request: RoleRequest) -> Result<RoleResponse> {
    let Payload::Roles(reply) = registry.request_roles(client, request, &|| true)? else {
        panic!()
    };
    Ok(reply)
}

fn activity(registry: &Registry, client: &ClientLease, eligible: bool) {
    assert_eq!(
        user(registry, client, RoleRequest::Activity { eligible }).unwrap(),
        RoleResponse::Activity {}
    );
}

fn snapshot(registry: &Registry, client: &ClientLease) -> (Vec<RoleGrant>, Vec<RoleApproval>) {
    let RoleResponse::Snapshot {
        grants, approvals, ..
    } = user(registry, client, RoleRequest::Snapshot {}).unwrap()
    else {
        panic!()
    };
    (grants, approvals)
}

fn approval(prompt: &RoleApproval, approve: bool) -> RoleRequest {
    RoleRequest::Decide {
        request_id: prompt.id.clone(),
        decision_generation: prompt.decision_generation,
        requester: prompt.requester.clone(),
        expected_holder: prompt.prior_holder.as_ref().map(|g| g.id.clone()),
        approve,
    }
}

fn join(channel: &ChannelId) -> AgentRequest {
    AgentRequest::ChannelJoin {
        channel_id: channel.clone(),
        reason: None,
    }
}

fn join_prompts(registry: &Registry, client: &ClientLease) -> Vec<JoinApproval> {
    let RoleResponse::Snapshot { join_approvals, .. } =
        user(registry, client, RoleRequest::Snapshot {}).unwrap()
    else {
        panic!()
    };
    join_approvals
}

fn answer(prompt: &JoinApproval, approve: bool) -> RoleRequest {
    RoleRequest::DecideJoin {
        request_id: prompt.id.clone(),
        decision_generation: prompt.decision_generation,
        requester: prompt.requester.clone(),
        channel_id: prompt.channel_id.clone(),
        approve,
    }
}

fn private_channel(registry: &Registry, name: &str, members: &[&Launch]) -> ChannelId {
    let ChannelResponse::Channel { channel } = channel(
        registry,
        None,
        ChannelRequest::Create {
            workspace_id: registry.snapshot().unwrap().workspaces.remove(0).id,
            name: name.into(),
            membership: MembershipMode::Explicit,
            members: members
                .iter()
                .map(|launch| binding(launch).participant_id)
                .collect(),
            settings: Default::default(),
        },
    )
    .unwrap() else {
        panic!("expected created channel");
    };
    channel.id
}

fn explicit_members(registry: &Registry, id: &ChannelId) -> Vec<ParticipantId> {
    let ChannelResponse::ExplicitMembers { members, .. } = channel(
        registry,
        None,
        ChannelRequest::ListExplicitMembers {
            channel_id: id.clone(),
            after: None,
            limit: 8,
        },
    )
    .unwrap() else {
        panic!("expected explicit members");
    };
    members
}

fn channels_db(root: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(root.join("state/channels.sqlite3")).unwrap()
}

fn invite(registry: &Registry, id: &ChannelId, launch: &Launch) {
    channel(
        registry,
        None,
        ChannelRequest::InviteUser {
            channel_id: id.clone(),
            target: binding(launch),
        },
    )
    .unwrap();
}

/// Take the one join pointer waiting for `launch`.
fn take_join_wake(registry: &Registry, launch: &Launch, receiver: &str) -> Value {
    let mut wake = subscribe(registry, launch, receiver);
    assert_eq!(
        validate_wake(registry, launch, receiver, &wake)["current"],
        true
    );
    assert_eq!(
        settle_wake(registry, launch, receiver, &wake)["recorded"],
        true
    );
    assert!(wake.get("role_wake").is_none() && wake.get("channel_wake").is_none());
    assert!(subscribe(registry, launch, receiver).is_null());
    wake["join_wake"].take()
}

fn event(stream: &mut UnixStream) -> Option<RoleEventKind> {
    let bytes = wire::read_frame(stream, wire::Kind::ClientEvent, wire::MAX_CLIENT_EVENT).unwrap();
    wire::decode_client_event(&bytes)
        .unwrap()
        .role_event()
        .unwrap()
        .map(|event| event.kind)
}

fn binding(launch: &Launch) -> ChannelMentionBinding {
    ChannelMentionBinding {
        participant_id: launch.channel_participant.clone().unwrap(),
        launch_id: launch.grant.launch_id.clone(),
        binding_generation: launch.binding_generation,
    }
}

fn switch_conversation(registry: &Registry, launch: &Launch) -> Launch {
    let before = launch.managed.conversation.as_ref().unwrap();
    let conversation_id = format!("{}-switched", before.id);
    let response = launch_request(
        registry,
        launch,
        Operation::HarnessEvent {
            launch_id: launch.grant.launch_id.clone(),
            token: launch.grant.token.clone(),
            event: CaptureEvent::Bind {
                conversation_id: conversation_id.clone(),
                source: before.source,
                expected_revision: Some(before.generation),
            },
        },
    )
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(response["accepted"], true);
    let after = registry.inner.captures.lock().unwrap().launches[&launch.grant.launch_id].clone();
    assert_eq!(
        after.managed.conversation.as_ref().unwrap().id,
        conversation_id,
    );
    assert_ne!(
        binding(&after).participant_id,
        binding(launch).participant_id
    );
    assert!(after.binding_generation > launch.binding_generation);
    after
}

fn desk_channel(registry: &Registry, workspace: &str) -> ChannelId {
    let ChannelResponse::Listed { channels, .. } = channel(
        registry,
        None,
        ChannelRequest::List {
            workspace_id: workspace.into(),
            after: None,
            limit: 8,
        },
    )
    .unwrap() else {
        panic!("expected workspace channels");
    };
    channels
        .into_iter()
        .find(|channel| channel.name == "#desk")
        .unwrap()
        .id
}

fn post_at_coordinator_fence<T>(
    registry: &Registry,
    request: ChannelRequest,
    change: impl FnOnce(&Registry) -> T,
) -> (ChannelResponse, T) {
    let change = std::cell::Cell::new(Some(change));
    let result = std::cell::Cell::new(None);
    let (response, _) = registry
        .inner
        .channels
        .request_routed(
            request,
            |ws, roster| registry.channel_authority_projected(ws, None, true, roster, &|| true),
            |_| true,
            || false,
            crate::channels::ChannelRoutes {
                workspace: None,
                exact_mentions: None,
                publish: &|targets| registry.inner.agents.publish_channel_work(targets),
                binding_live: &|id, generation| registry.channel_binding_live(id, generation),
                direct_peer: &|_| unreachable!("not a direct channel"),
                fence_user_mentions: &|ws, bindings| {
                    if let Some(change) = change.take() {
                        result.set(Some(change(registry)));
                    }
                    registry.fence_user_mentions(ws, bindings)
                },
            },
        )
        .unwrap();
    (
        response,
        result.into_inner().expect("post never fenced its route"),
    )
}

fn set(workspace: &str, launch: Option<&Launch>) -> RoleRequest {
    RoleRequest::Set {
        workspace_id: workspace.into(),
        role: ROLE,
        target: launch.map(binding),
    }
}

fn grant(reply: RoleResponse) -> RoleGrant {
    let RoleResponse::Updated { grant: Some(grant) } = reply else {
        panic!("{reply:?}")
    };
    grant
}

fn status(registry: &Registry, launch: &Launch) -> Value {
    agent(registry, launch, AgentRequest::RoleStatus { role: ROLE })
}

fn read_agent(
    registry: &Registry,
    launch: &Launch,
    channel: &ChannelId,
    post: &Value,
) -> Result<Value> {
    agent_result(
        registry,
        launch,
        AgentRequest::ChannelRead {
            channel_id: channel.clone(),
            message_id: MessageId(post["message"]["id"].as_str().unwrap().into()),
            offset: None,
            max_bytes: None,
        },
    )
}

fn stop_for_recovery(registry: &Registry, server: &ServerGuard) {
    use bkpr_protocol::administration as admin;
    let session = registry.session_info();
    let mut stream = UnixStream::connect(&server.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    admin::write_request(
        &mut stream,
        &admin::Request::Stop {
            expected: admin::Identity::Session {
                session_id: session.session_id.clone(),
                daemon_id: session.daemon_id.clone(),
                session_instance_id: session.session_instance_id.clone(),
            },
        },
    )
    .unwrap();
    assert_eq!(
        admin::read_response(&mut stream).unwrap(),
        admin::Response::Stopped {}
    );
}

fn recover_as_fixture(
    registry: &Registry,
    root: &Path,
    pane_id: &str,
    native: &str,
    gate: bool,
) -> PathBuf {
    // Use the fixture executable for the process only. Registry still owns the
    // automatic layout restoration, reservation and authenticated participant handoff.
    let workspace = registry.snapshot().unwrap().workspaces.remove(0);
    let window = workspace.windows.iter().find(|window| {
        matches!(&window.layout, Some(LayoutNode::Leaf { pane_id: id }) if id == pane_id)
    }).unwrap();
    let expected = registry
        .recovery_candidates()
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.pane_id == pane_id)
        .unwrap()
        .harness;
    let spec = launch_spec(root, "first", native);
    if gate {
        fs::write(spec.home.join("hold-native-bind"), []).unwrap();
    }
    if native != expected.conversation_id {
        fs::write(
            spec.home.join("expect-bind-refused"),
            &expected.conversation_id,
        )
        .unwrap();
    }
    let home = spec.home.clone();
    registry
        .spawn_inner(
            SpawnTarget::Restore {
                pane_id: pane_id.into(),
                workspace_id: workspace.id,
                window_id: window.id.clone(),
            },
            spec,
            Some(recovery::ResumeAttempt {
                source: pane_id.into(),
                expected,
                workspace: None,
            }),
            None,
        )
        .unwrap();
    await_file(&home.join("native-ready"));
    home
}

fn await_coordinator(registry: &Registry, client: &ClientLease) -> RoleGrant {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let [grant] = snapshot(registry, client).0.as_mut_slice() {
            return grant.clone();
        }
        assert!(
            Instant::now() < deadline,
            "verified coordinator was not restored"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn assign_fixture_coordinator(registry: &Registry, launch: &Launch) -> RoleGrant {
    let (client, _stream) = registry.test_role_client();
    activity(registry, &client, true);
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    grant(user(registry, &client, set(&workspace, Some(launch))).unwrap())
}

#[test]
fn coordinator_recovery_replaces_the_tenure_but_not_its_archived_authority() {
    let root = private_root();
    let (registry, server, first, _) = open_channel_pair(root.path());
    let original = assign_fixture_coordinator(&registry, &first);
    let desk = desk_channel(&registry, &original.workspace_id);
    let old_post = agent_channel(
        &registry,
        &first,
        post(&desk, "old delegation", PostIntent::Note),
    )
    .unwrap();
    agent_channel(
        &registry,
        &first,
        post(&original.channel_id, "private archive", PostIntent::Note),
    )
    .unwrap();
    let session_id = registry.session_info().session_id.clone();
    registry
        .inner
        .channels
        .with_request_capacity_exhausted(|| stop_for_recovery(&registry, &server));
    drop(server);
    drop(registry);

    let (registry, _server) = open(root.path());
    assert_eq!(registry.session_info().session_id, session_id);
    let (client, _stream) = registry.test_role_client();
    let home = recover_as_fixture(&registry, root.path(), &first.grant.pane_id, "first", true);
    assert!(snapshot(&registry, &client).0.is_empty());
    assert!(channel(&registry, None, history(&original.channel_id)).is_ok());
    // The marker follows the native bind receipt. Keep the writer busy until
    // the role worker has actually tried to redeem the binding.
    let (observed, busy) = std::sync::mpsc::sync_channel(1);
    registry.inner.roles.notify_restore_busy(observed);
    let recovered = registry
        .inner
        .channels
        .with_stopping_store(|_store| {
            fs::write(home.join("release-native-bind"), []).unwrap();
            let recovered = live(&registry, &home);
            assert_eq!(
                busy.recv_timeout(Duration::from_secs(3)).unwrap(),
                "channel-store"
            );
            Ok(recovered)
        })
        .unwrap();
    let restored = await_coordinator(&registry, &client);
    assert_eq!(restored.workspace_id, original.workspace_id);
    assert_ne!(restored.id, original.id);
    assert_ne!(restored.channel_id, original.channel_id);
    assert_eq!(restored.holder, binding(&recovered));
    assert_ne!(restored.holder.launch_id, original.holder.launch_id);
    assert_eq!(
        restored.holder.participant_id,
        original.holder.participant_id
    );
    assert!(channel(&registry, Some(&recovered), history(&original.channel_id)).is_err());
    let old = read_agent(&registry, &recovered, &desk, &old_post).unwrap();
    assert_eq!(old["message"]["role"]["grant_id"], original.id.0);
    assert!(old["current_delegation"].is_null());
    assert!(channel(&registry, Some(&recovered), history(&restored.channel_id)).is_ok());
}

#[test]
fn coordinator_recovery_does_not_override_an_explicit_clear_or_replacement() {
    for replace in [false, true] {
        let root = private_root();
        let (registry, server, first, _) = open_channel_pair(root.path());
        let original = assign_fixture_coordinator(&registry, &first);
        stop_for_recovery(&registry, &server);
        drop(server);
        drop(registry);

        let (registry, _server) = open(root.path());
        let (client, _stream) = registry.test_role_client();
        activity(&registry, &client, true);
        let home = recover_as_fixture(&registry, root.path(), &first.grant.pane_id, "first", true);
        if replace {
            let other = add_channel_peer(&registry, launch_spec(root.path(), "new", "replacement"));
            agent(&registry, &other, AgentRequest::RoleRequest { role: ROLE });
            let prompt = snapshot(&registry, &client).1.pop().unwrap();
            let replacement = grant(user(&registry, &client, approval(&prompt, true)).unwrap());
            assert_eq!(
                snapshot(&registry, &client).0,
                std::slice::from_ref(&replacement)
            );
            assert_eq!(
                agent(
                    &registry,
                    &other,
                    AgentRequest::RoleRelease {
                        role: ROLE,
                        grant_id: replacement.id,
                    }
                )["released"],
                true
            );
        } else {
            user(&registry, &client, set(&original.workspace_id, None)).unwrap();
        }
        fs::write(home.join("release-native-bind"), []).unwrap();
        let recovered = live(&registry, &home);
        assert!(status(&registry, &recovered)["grant"].is_null());
        assert!(snapshot(&registry, &client).0.is_empty());
        assert!(
            !registry
                .inner
                .state
                .lock()
                .unwrap()
                .pending_coordinators
                .contains_key(&original.workspace_id)
        );
    }
}

#[test]
fn coordinator_recovery_is_spent_even_when_the_automatic_bind_fails() {
    let root = private_root();
    let (registry, server, first, _) = open_channel_pair(root.path());
    assign_fixture_coordinator(&registry, &first);
    stop_for_recovery(&registry, &server);
    drop(server);
    drop(registry);

    let (registry, server) = open(root.path());
    let home = recover_as_fixture(
        &registry,
        root.path(),
        &first.grant.pane_id,
        "different",
        false,
    );
    let recovered = live(&registry, &home);
    assert_eq!(
        fs::read_to_string(home.join("bind-refused")).unwrap(),
        recovered.grant.launch_id
    );
    assert_eq!(recovered.channel_participant, first.channel_participant);
    assert!(status(&registry, &recovered)["grant"].is_null());
    assert!(
        registry
            .inner
            .state
            .lock()
            .unwrap()
            .pending_coordinators
            .is_empty()
    );
    stop_for_recovery(&registry, &server);
    drop(server);
    drop(registry);
    fs::remove_file(home.join("expect-bind-refused")).unwrap();

    let (registry, _server) = open(root.path());
    recover_as_fixture(&registry, root.path(), &first.grant.pane_id, "first", false);
    let recovered = live(&registry, &home);
    assert_eq!(recovered.channel_participant, first.channel_participant);
    assert!(status(&registry, &recovered)["grant"].is_null());
}

#[test]
fn coordinator_recovery_does_not_follow_an_explicit_native_resume() {
    let root = private_root();
    let (registry, server, first, _) = open_channel_pair(root.path());
    let original = assign_fixture_coordinator(&registry, &first);
    stop_for_recovery(&registry, &server);
    drop(server);
    drop(registry);

    let (registry, _server) = open(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0);
    let window = channel_peer_window(&workspace, &first);
    let source = &first.grant.pane_id;
    let expected = registry
        .recovery_candidates()
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.pane_id == *source)
        .unwrap()
        .harness;
    let spec = launch_spec(root.path(), "first", "first");
    registry
        .spawn_inner(
            SpawnTarget::Reopen {
                workspace_id: workspace.id.clone(),
                window_id: window.id.clone(),
                expected_revision: window.revision,
                pane_id: source.clone(),
            },
            spec.clone(),
            Some(recovery::ResumeAttempt {
                source: source.clone(),
                expected,
                workspace: None,
            }),
            None,
        )
        .unwrap();
    let resumed = live(&registry, &spec.home);
    assert_ne!(resumed.grant.pane_id, *source);
    assert_eq!(resumed.channel_participant, first.channel_participant);
    assert!(status(&registry, &resumed)["grant"].is_null());
    assert!(channel(&registry, Some(&resumed), history(&original.channel_id)).is_err());
}

#[test]
#[cfg(target_os = "linux")]
fn coordinator_recovery_waits_for_an_admitted_first_approval() {
    let root = private_root();
    let (registry, server, first, _) = open_channel_pair(root.path());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    agent(&registry, &first, AgentRequest::RoleRequest { role: ROLE });
    let prompt = snapshot(&registry, &client).1.pop().unwrap();
    let (entered, paused) = std::sync::mpsc::sync_channel(0);
    let (resume, release) = std::sync::mpsc::sync_channel(0);
    registry.inner.roles.pause_prepare(Arc::new(SpawnBarrier {
        entered,
        resume: Mutex::new(release),
    }));
    let approved = thread::scope(|scope| {
        let deciding =
            scope.spawn(|| grant(user(&registry, &client, approval(&prompt, true)).unwrap()));
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
        let stopping = scope.spawn(|| stop_for_recovery(&registry, &server));
        let closing = registry.test_wait_for_closing();
        resume.send(()).unwrap();
        assert!(closing);
        let approved = deciding.join().unwrap();
        stopping.join().unwrap();
        approved
    });
    drop(server);
    drop(registry);

    let (registry, _server) = open(root.path());
    let (client, _stream) = registry.test_role_client();
    let home = recover_as_fixture(&registry, root.path(), &first.grant.pane_id, "first", false);
    let recovered = live(&registry, &home);
    let after = await_coordinator(&registry, &client);
    assert_eq!(approved.origin, RoleOrigin::Approval);
    assert_eq!(after.origin, approved.origin);
    assert_eq!(after.holder, binding(&recovered));
    assert_ne!(after.id, approved.id);
}

#[test]
fn coordinator_recovery_reports_an_unknown_post_rename_checkpoint() {
    let root = private_root();
    let (registry, server, first, _) = open_channel_pair(root.path());
    let original = assign_fixture_coordinator(&registry, &first);
    stop_for_recovery(&registry, &server);
    drop(server);
    let mut saved = read_record(&registry.inner.root).unwrap().unwrap();
    saved.registry.revision += 1;
    let error = persist_with_directory_sync(&registry.inner.root, &saved, |_| {
        Err(std::io::Error::other("fixture directory sync failure"))
    })
    .unwrap_err();
    assert!(error.to_string().contains("checkpoint durability unknown"));
    drop(registry);

    let (registry, _server) = open(root.path());
    let (client, _stream) = registry.test_role_client();
    assert!(registry.snapshot().unwrap().revision >= saved.registry.revision);
    assert!(snapshot(&registry, &client).0.is_empty());
    let home = recover_as_fixture(&registry, root.path(), &first.grant.pane_id, "first", false);
    let recovered = live(&registry, &home);
    let after = await_coordinator(&registry, &client);
    assert_eq!(after.holder, binding(&recovered));
    assert_ne!(after.id, original.id);
}

#[test]
fn coordinator_recovery_spends_a_missing_directory_before_native_spawn() {
    let root = private_root();
    let (registry, server, first, second) = open_channel_pair(root.path());
    let original = assign_fixture_coordinator(&registry, &first);
    send(
        &registry,
        Operation::PaneTerminate {
            pane_id: second.grant.pane_id,
        },
    );
    stop_for_recovery(&registry, &server);
    drop(server);
    drop(registry);
    fs::rename(root.path().join("first"), root.path().join("removed-first")).unwrap();

    let (registry, _server) = open(root.path());
    let bootstrap = registry
        .bootstrap(launch_spec(root.path(), "unused", "unused"))
        .unwrap();
    assert!(
        bootstrap["failures"][0]["error"]
            .as_str()
            .unwrap()
            .contains("working directory is missing")
    );
    assert_eq!(
        registry.recovery_candidates().unwrap()[0].pane_id,
        first.grant.pane_id
    );
    assert!(
        !registry
            .inner
            .state
            .lock()
            .unwrap()
            .pending_coordinators
            .contains_key(&original.workspace_id)
    );
    let (client, _stream) = registry.test_role_client();
    assert!(snapshot(&registry, &client).0.is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn coordinator_recovery_rejects_late_explicit_pane_termination() {
    for with_view in [false, true] {
        let root = private_root();
        let (registry, server, first, _) = open_channel_pair(root.path());
        let original = assign_fixture_coordinator(&registry, &first);
        let pane_id = &first.grant.pane_id;
        let pane = registry.inner.state.lock().unwrap().live[pane_id].clone();
        let request = if with_view {
            let view = send(
                &registry,
                Operation::Pane {
                    pane_id: pane_id.clone(),
                    request: PaneRequest::Attach {
                        spec: bkpr_protocol::ViewSpec {
                            size: Size {
                                cols: 80,
                                rows: 24,
                                cell_width: 8,
                                cell_height: 16,
                            },
                            visible: true,
                            interactive: true,
                            input: true,
                            clipboard: false,
                            kitty_graphics: false,
                        },
                    },
                },
            );
            Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Terminate {
                    view_id: view["view_id"].as_str().unwrap().into(),
                },
            }
        } else {
            Operation::PaneTerminate {
                pane_id: pane_id.clone(),
            }
        };
        let (entered, paused) = std::sync::mpsc::sync_channel(0);
        let (resume, release) = std::sync::mpsc::sync_channel(0);
        let release = Mutex::new(release);
        let mut callback = pane.shared.before_terminate.lock().unwrap();
        let revoke = callback.take().unwrap();
        *callback = Some(Arc::new(move || {
            entered.send(()).unwrap();
            release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            revoke()
        }));
        drop(callback);
        thread::scope(|scope| {
            let terminating = scope.spawn(|| wire(&server.socket, request));
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            let stopping = scope.spawn(|| stop_for_recovery(&registry, &server));
            let closing = registry.test_wait_for_closing();
            resume.send(()).unwrap();
            assert!(closing);
            let response = terminating.join().unwrap();
            assert_eq!(response["ok"], false, "{response}");
            assert!(
                response["error"]
                    .as_str()
                    .unwrap()
                    .contains("pane termination was not accepted"),
                "{response}"
            );
            stopping.join().unwrap();
        });
        drop(pane);
        drop(server);
        drop(registry);
        let (registry, _server) = open(root.path());
        let (client, _stream) = registry.test_role_client();
        recover_as_fixture(&registry, root.path(), pane_id, "first", false);
        assert_ne!(await_coordinator(&registry, &client).id, original.id);
    }
}

#[test]
fn user_invites_add_exact_live_members_without_replacing_concurrent_edits() {
    use bkpr_protocol::channels::ChannelChangeKind;

    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let create = |workspace: &str, name: &str, membership| {
        let ChannelResponse::Channel { channel } = channel(
            &registry,
            None,
            ChannelRequest::Create {
                workspace_id: workspace.into(),
                name: name.into(),
                membership,
                members: vec![],
                settings: Default::default(),
            },
        )
        .unwrap() else {
            panic!("expected created channel");
        };
        channel.id
    };
    let restricted = create(&workspace, "invite test", MembershipMode::Explicit);
    let wide = create(&workspace, "wide test", MembershipMode::WorkspaceWide);
    let invite = |channel_id: &ChannelId, target| ChannelRequest::InviteUser {
        channel_id: channel_id.clone(),
        target,
    };
    let request = |request| channel(&registry, None, request);
    let first_binding = binding(&first);
    let second_binding = binding(&second);
    let ChannelResponse::History { cursor, .. } = request(history(&restricted)).unwrap() else {
        panic!("expected change baseline");
    };
    assert!(
        agent_channel(
            &registry,
            &first,
            invite(&restricted, second_binding.clone())
        )
        .is_err()
    );
    assert!(agent_channel(&registry, &second, history(&restricted)).is_err());
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            request(invite(&restricted, first_binding.clone())).unwrap()
        });
        start.wait();
        let second = request(invite(&restricted, second_binding.clone())).unwrap();
        assert_eq!(first.join().unwrap(), second);
    });
    assert_eq!(
        request(invite(&restricted, second_binding.clone())).unwrap(),
        request(invite(&restricted, first_binding.clone())).unwrap()
    );
    let mut expected = [
        first_binding.participant_id.clone(),
        second_binding.participant_id.clone(),
    ];
    expected.sort_unstable();
    assert_eq!(
        request(ChannelRequest::ListExplicitMembers {
            channel_id: restricted.clone(),
            after: None,
            limit: 8,
        })
        .unwrap(),
        ChannelResponse::ExplicitMembers {
            members: expected.into(),
            next_after: None
        }
    );
    assert!(agent_channel(&registry, &second, history(&restricted)).is_ok());

    let stale = ChannelMentionBinding {
        binding_generation: second_binding.binding_generation + 1,
        ..second_binding.clone()
    };
    assert!(request(invite(&restricted, stale)).is_err());
    assert!(request(invite(&wide, second_binding.clone())).is_err());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let tenure = grant(user(&registry, &client, set(&workspace, Some(&first))).unwrap());
    assert!(request(invite(&tenure.channel_id, second_binding.clone())).is_err());
    let dm = agent(
        &registry,
        &first,
        direct_post(&second.grant.launch_id, "private", "invite-test"),
    );
    let dm = ChannelId(dm["channel_id"].as_str().unwrap().into());
    assert!(request(invite(&dm, second_binding.clone())).is_err());
    let foreign_spec = launch_spec(root.path(), "foreign", "foreign");
    let foreign = send(
        &registry,
        Operation::WorkspaceCreate {
            name: None,
            initial: Some(foreign_spec),
        },
    );
    let foreign = create(
        foreign["workspace_id"].as_str().unwrap(),
        "foreign test",
        MembershipMode::Explicit,
    );
    assert!(request(invite(&foreign, second_binding)).is_err());
    for id in [
        &wide,
        &tenure.channel_id,
        &dm,
        &foreign,
        &ChannelId("unknown".into()),
        &ChannelId("#team".into()),
    ] {
        let error = agent_result(&registry, &second, join(id)).unwrap_err();
        assert_eq!(error.to_string(), "channel unavailable");
    }

    let ChannelResponse::Changes {
        changes,
        more: false,
        ..
    } = request(ChannelRequest::Subscribe {
        channel_id: restricted,
        after: Some(cursor),
        limit: 8,
        wait_ms: 2_000,
    })
    .unwrap()
    else {
        panic!("expected membership changes");
    };
    assert_eq!(
        changes.iter().map(|change| change.kind).collect::<Vec<_>>(),
        [ChannelChangeKind::Membership, ChannelChangeKind::Membership]
    );
}

#[test]
fn coordinator_alias_fences_tenure_without_changing_named_mentions_or_retries() {
    use bkpr_protocol::channels::{ChannelSettings, WakePolicy};

    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let channel_request = |request| channel(&registry, None, request);
    let create = |name: &str, membership, members| {
        let ChannelResponse::Channel { channel } = channel_request(ChannelRequest::Create {
            workspace_id: workspace.clone(),
            name: name.into(),
            membership,
            members,
            settings: ChannelSettings {
                user_wake: WakePolicy::AddressedOnly,
                ..ChannelSettings::default()
            },
        })
        .unwrap() else {
            panic!("expected created channel");
        };
        channel.id
    };
    let shared = create("addressed", MembershipMode::WorkspaceWide, vec![]);
    let private = create(
        "restricted",
        MembershipMode::Explicit,
        vec![binding(&second).participant_id],
    );
    let roster = |id: &ChannelId| {
        let ChannelResponse::UserRoster { participants, .. } =
            channel_request(ChannelRequest::UserRoster {
                workspace_id: workspace.clone(),
                channel_id: Some(id.clone()),
                after: None,
                limit: 8,
            })
            .unwrap()
        else {
            panic!("expected channel roster");
        };
        participants
            .into_iter()
            .find_map(|row| Some((row.binding?, row.role?.grant_id)))
    };
    assert!(roster(&shared).is_none());
    let grant_first = grant(user(&registry, &client, set(&workspace, Some(&first))).unwrap());
    let (target, tenure) = roster(&shared).unwrap();
    assert_eq!(target, binding(&first));
    assert_eq!(tenure, grant_first.id);
    assert!(roster(&private).is_none());

    let alias = |id: &ChannelId, text, target: &ChannelMentionBinding, tenure: &RoleGrantId| {
        let ChannelRequest::PostUser {
            channel_id,
            post,
            bindings,
        } = mention_as_user(id, text, target.clone())
        else {
            unreachable!();
        };
        ChannelRequest::PostUserWithCoordinator {
            channel_id,
            post,
            bindings,
            coordinator_grant_id: tenure.clone(),
        }
    };
    let addressed = |request, expected: &ChannelMentionBinding| {
        let alias = matches!(&request, ChannelRequest::PostUserWithCoordinator { .. });
        let response = channel_request(request).unwrap();
        let ChannelResponse::Posted {
            message,
            wake_count: 1,
            ..
        } = &response
        else {
            panic!("expected exactly one addressed wake: {response:?}");
        };
        assert_eq!(
            message.mentions,
            std::slice::from_ref(&expected.participant_id)
        );
        assert_eq!(
            message
                .coordinator_addressee
                .as_ref()
                .map(|actor| &actor.id),
            alias.then_some(&expected.participant_id)
        );
        response
    };
    let restricted = alias(&private, "cannot access @coordinator", &target, &tenure);
    assert!(channel_request(restricted).is_err());
    let prior = alias(&shared, "original @coordinator", &target, &tenure);
    let prior_receipt = addressed(prior.clone(), &target);

    let grant_second = grant(user(&registry, &client, set(&workspace, Some(&second))).unwrap());
    let (replacement, replacement_id) = roster(&shared).unwrap();
    assert_eq!(replacement, binding(&second));
    assert_eq!(replacement_id, grant_second.id);
    let stale = alias(&shared, "stale @coordinator", &target, &tenure);
    let error = channel_request(stale.clone()).unwrap_err().to_string();
    assert!(error.contains("select @coordinator again"), "{error}");
    let mismatch = alias(&shared, "wrong holder", &target, &replacement_id);
    assert!(channel_request(mismatch).is_err());
    assert_eq!(channel_request(prior).unwrap(), prior_receipt);
    addressed(
        mention_as_user(&shared, "named first", target.clone()),
        &target,
    );
    addressed(
        alias(
            &shared,
            "replacement @coordinator",
            &replacement,
            &replacement_id,
        ),
        &replacement,
    );

    let rebound = switch_conversation(&registry, &second);
    let (rebound_target, rebound_id) = roster(&shared).unwrap();
    assert_eq!(rebound_target, binding(&rebound));
    assert_eq!(rebound_target.launch_id, replacement.launch_id);
    assert_eq!(rebound_id, replacement_id);
    let stale_binding = alias(
        &shared,
        "old conversation @coordinator",
        &replacement,
        &replacement_id,
    );
    let error = channel_request(stale_binding).unwrap_err().to_string();
    assert!(error.contains("refresh the roster"), "{error}");
    addressed(
        alias(
            &shared,
            "switched conversation @coordinator",
            &rebound_target,
            &rebound_id,
        ),
        &rebound_target,
    );

    user(&registry, &client, set(&workspace, None)).unwrap();
    assert!(roster(&shared).is_none());
    let regrant = grant(user(&registry, &client, set(&workspace, Some(&first))).unwrap());
    assert_ne!(regrant.id, tenure);
    assert!(channel_request(stale).is_err());
    let changed_key_fingerprint = alias(&shared, "original @coordinator", &target, &regrant.id);
    let error = channel_request(changed_key_fingerprint)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("conflicts with an existing retry key"),
        "{error}"
    );
    assert!(matches!(
        channel_request(post(&shared, "literal @coordinator", PostIntent::Note)).unwrap(),
        ChannelResponse::Posted { message, wake_count: 0, .. } if message.mentions.is_empty()
    ));
    let ChannelResponse::History { messages, .. } = channel_request(history(&shared)).unwrap()
    else {
        panic!("expected channel history");
    };
    assert_eq!(
        messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        [
            "original @coordinator",
            "named first",
            "replacement @coordinator",
            "switched conversation @coordinator",
            "literal @coordinator"
        ]
    );
}

#[test]
fn desk_keeps_the_admitted_coordinator_in_wakes_history_and_exact_retries() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let request = |request| channel(&registry, None, request).unwrap();
    let desk = &desk_channel(&registry, &workspace);
    let first_receiver = receiver(&registry, &first);
    let second_receiver = receiver(&registry, &second);
    let settle_role = |launch, receiver: &str, change: &str| {
        let wake = subscribe(&registry, launch, receiver);
        assert_eq!(wake["role_wake"]["change"], change);
        assert_eq!(
            settle_wake(&registry, launch, receiver, &wake)["recorded"],
            true
        );
    };
    let claim_addressed = |launch, receiver: &str, message: &MessageId| {
        let wake = subscribe(&registry, launch, receiver);
        assert_eq!(wake["channel_wake"]["addressed_message_id"], message.0);
        assert_eq!(wake["channel_wake"]["pending_count"], 1);
        assert_eq!(
            settle_wake(&registry, launch, receiver, &wake)["recorded"],
            true
        );
    };
    let posted = |response| {
        let ChannelResponse::Posted {
            message,
            wake_count: 1,
            ..
        } = response
        else {
            panic!("expected a single wake: {response:?}");
        };
        message
    };

    send(
        &registry,
        Operation::PaneRename {
            pane_id: first.grant.pane_id.clone(),
            title: "Initial coordinator".into(),
        },
    );
    user(&registry, &client, set(&workspace, Some(&first))).unwrap();
    settle_role(&first, &first_receiver, "granted");
    let body = "Original note with literal @coordinator";
    let mut original = post(desk, body, PostIntent::Note);
    let ChannelRequest::Post { post: draft, .. } = &mut original else {
        unreachable!();
    };
    let user_id = registry
        .channel_authority(&workspace, None, false, &|| true)
        .unwrap()
        .actor
        .id;
    draft.mentions.push(user_id.clone());
    let receipt = request(original.clone());
    let admitted = posted(receipt.clone());
    assert_eq!(admitted.mentions, [user_id, binding(&first).participant_id]);
    assert!(admitted.mention_spans.is_empty());
    let addressee = admitted.coordinator_addressee.as_ref().unwrap();
    assert_eq!(addressee.id, binding(&first).participant_id);
    assert_eq!(addressee.display_name, "Initial coordinator");
    claim_addressed(&first, &first_receiver, &admitted.id);
    assert!(subscribe(&registry, &second, &second_receiver).is_null());
    send(
        &registry,
        Operation::PaneRename {
            pane_id: first.grant.pane_id.clone(),
            title: "Renamed coordinator".into(),
        },
    );
    let named_holder = posted(request(mention_as_user(
        desk,
        "Ordinary name for the current holder",
        binding(&first),
    )));
    assert!(named_holder.coordinator_addressee.is_none());
    claim_addressed(&first, &first_receiver, &named_holder.id);

    let explicit = posted(request(mention_as_user(
        desk,
        "Explicit override @Same label",
        binding(&second),
    )));
    assert_eq!(explicit.mentions, [binding(&second).participant_id]);
    assert_eq!(explicit.mention_spans.len(), 1);
    assert!(explicit.coordinator_addressee.is_none());
    claim_addressed(&second, &second_receiver, &explicit.id);
    assert!(subscribe(&registry, &first, &first_receiver).is_null());

    user(&registry, &client, set(&workspace, Some(&second))).unwrap();
    settle_role(&first, &first_receiver, "revoked");
    settle_role(&second, &second_receiver, "granted");
    assert_eq!(request(original.clone()), receipt);
    assert!(subscribe(&registry, &first, &first_receiver).is_null());
    assert!(subscribe(&registry, &second, &second_receiver).is_null());
    let replacement = posted(request(post(desk, "After replacement", PostIntent::Note)));
    assert_eq!(replacement.mentions, [binding(&second).participant_id]);
    claim_addressed(&second, &second_receiver, &replacement.id);

    let previous = second.clone();
    let (response, rebound) = post_at_coordinator_fence(
        &registry,
        post(desk, "Rebind during post admission", PostIntent::Note),
        move |registry| switch_conversation(registry, &previous),
    );
    let rebound_receiver = receiver(&registry, &rebound);
    let current = posted(response);
    let rebound_id = binding(&rebound).participant_id;
    assert_eq!(
        current.coordinator_addressee.as_ref().unwrap().id,
        rebound_id
    );
    assert_eq!(current.mentions, [rebound_id]);
    claim_addressed(&rebound, &rebound_receiver, &current.id);
    assert!(subscribe(&registry, &first, &first_receiver).is_null());
    assert_eq!(request(original), receipt);
    let ChannelResponse::Message { mut message } = request(ChannelRequest::Read {
        supports_attachment_spans: false,
        supports_events: false,
        channel_id: desk.clone(),
        message_id: admitted.id.clone(),
        supports_file_attachments: true,
    }) else {
        panic!("expected an exact message read");
    };
    assert_eq!(message.text, body);
    assert_eq!(message.message, admitted);
    let content_bytes = message.content_bytes();
    let addressee = message.message.coordinator_addressee.take().unwrap();
    assert_eq!(
        content_bytes - message.content_bytes(),
        addressee.id.as_ref().len() + addressee.display_name.len()
    );
    let compact = agent_channel(&registry, &first, history(desk)).unwrap();
    assert_eq!(
        compact["messages"][0]["coordinator_addressee"]["display_name"],
        "Initial coordinator"
    );
    let ChannelResponse::History { messages, .. } = request(history(desk)) else {
        panic!("expected channel history");
    };
    assert_eq!(
        messages
            .into_iter()
            .map(|message| message.message)
            .collect::<Vec<_>>(),
        [admitted, named_holder, explicit, replacement, current]
    );
}

#[test]
fn coordinator_unbound_during_post_admission_does_not_broadcast() {
    let root = private_root();
    let (registry, _server, holder, peer) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let desk = desk_channel(&registry, &workspace);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let tenure = grant(user(&registry, &client, set(&workspace, Some(&holder))).unwrap());
    let peer_receiver = receiver(&registry, &peer);

    let request = post(&desk, "Unbind during post admission", PostIntent::Note);
    let (receipt, ()) = post_at_coordinator_fence(&registry, request.clone(), move |registry| {
        let response = launch_request(
            registry,
            &holder,
            Operation::HarnessEvent {
                launch_id: holder.grant.launch_id.clone(),
                token: holder.grant.token.clone(),
                event: CaptureEvent::Unbind {
                    expected_revision: holder.binding_generation,
                    conversation: holder.managed.conversation.clone(),
                },
            },
        )
        .unwrap()
        .into_json()
        .unwrap();
        assert_eq!(response["accepted"], true);
        assert!(response["binding"]["conversation"].is_null());
        let captures = registry.inner.captures.lock().unwrap();
        assert!(captures.launches[&holder.grant.launch_id].channel_launch_alive());
    });
    assert_eq!(snapshot(&registry, &client).0, [tenure]);
    assert!(matches!(
        &receipt,
        ChannelResponse::Posted { message, wake_count: 0, .. }
            if message.mentions.is_empty() && message.coordinator_addressee.is_none()
    ));
    assert_eq!(channel(&registry, None, request).unwrap(), receipt);
    assert!(subscribe(&registry, &peer, &peer_receiver).is_null());
}

#[test]
fn coordinator_exit_during_post_admission_broadcasts_to_fresh_binding_and_pins_receipt() {
    let root = private_root();
    let (registry, _server, holder, peer) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let desk = desk_channel(&registry, &workspace);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    user(&registry, &client, set(&workspace, Some(&holder))).unwrap();

    let request = post(&desk, "Exit during post admission", PostIntent::Note);
    let (receipt, peer) = post_at_coordinator_fence(&registry, request.clone(), move |registry| {
        let peer = switch_conversation(registry, &peer);
        let process = crate::harness_process::process(holder.root.pid)
            .unwrap()
            .unwrap();
        assert_eq!(process.identity, holder.root.identity);
        crate::test_process::signal(process.pid, rustix::process::Signal::KILL);
        let lifetime = holder.channel_lifetime.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lifetime.is_alive() {
            assert!(
                Instant::now() < deadline,
                "fixture Coordinator did not exit"
            );
            thread::sleep(Duration::from_millis(5));
        }
        peer
    });
    let ChannelResponse::Posted {
        message,
        wake_count: 1,
        ..
    } = &receipt
    else {
        panic!("expected a wake for the surviving peer: {receipt:?}");
    };
    assert!(message.mentions.is_empty());
    assert!(message.coordinator_addressee.is_none());

    let peer_receiver = receiver(&registry, &peer);
    let wake = subscribe(&registry, &peer, &peer_receiver);
    let pointer = &wake["channel_wake"];
    assert_eq!(pointer["channel_id"], desk.0);
    assert_eq!(pointer["pending_count"], 1);
    assert!(pointer.get("addressed_message_id").is_none());
    let items = agent(
        &registry,
        &peer,
        AgentRequest::ChannelWake {
            batch_id: pointer["batch_id"].as_str().unwrap().into(),
            max_body_bytes: None,
            include_source: false,
        },
    );
    assert_eq!(items["messages"][0]["id"], message.id.0);
    assert_eq!(items["messages"][0]["addressed"], false);
    assert_eq!(
        settle_wake(&registry, &peer, &peer_receiver, &wake)["recorded"],
        true
    );

    user(&registry, &client, set(&workspace, Some(&peer))).unwrap();
    let role_wake = subscribe(&registry, &peer, &peer_receiver);
    assert_eq!(role_wake["role_wake"]["change"], "granted");
    assert_eq!(
        settle_wake(&registry, &peer, &peer_receiver, &role_wake)["recorded"],
        true
    );
    assert_eq!(channel(&registry, None, request).unwrap(), receipt);
    assert!(subscribe(&registry, &peer, &peer_receiver).is_null());
}

#[test]
fn coordinator_first_broadcasts_on_vacancy_but_not_around_explicit_membership() {
    use bkpr_protocol::channels::{ChannelSettings, WakePolicy};

    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let request = |request| channel(&registry, None, request).unwrap();
    let second_id = binding(&second).participant_id;
    let ChannelResponse::Channel {
        channel: restricted,
    } = request(ChannelRequest::Create {
        workspace_id: workspace.clone(),
        name: "restricted".into(),
        membership: MembershipMode::Explicit,
        members: vec![second_id.clone()],
        settings: ChannelSettings {
            user_wake: WakePolicy::CoordinatorFirst,
            agent_wake: WakePolicy::CoordinatorFirst,
            ..ChannelSettings::default()
        },
    })
    else {
        panic!("expected created channel");
    };
    assert!(matches!(
        request(post(&restricted.id, "No holder in workspace", PostIntent::Note)),
        ChannelResponse::Posted { message, wake_count: 1, .. }
            if message.mentions.is_empty() && message.coordinator_addressee.is_none()
    ));
    user(&registry, &client, set(&workspace, Some(&first))).unwrap();
    let excluded = post(&restricted.id, "Holder outside channel", PostIntent::Note);
    let receipt = request(excluded.clone());
    assert!(matches!(
        &receipt,
        ChannelResponse::Posted { message, wake_count: 0, .. }
            if message.mentions.is_empty() && message.coordinator_addressee.is_none()
    ));
    assert!(channel(&registry, Some(&first), history(&restricted.id)).is_err());
    assert!(matches!(
        request(mention_as_user(&restricted.id, "Named member", binding(&second))),
        ChannelResponse::Posted { message, wake_count: 1, .. } if message.mentions == [second_id.clone()]
    ));

    let first_id = binding(&first).participant_id;
    request(ChannelRequest::SetMembership {
        channel_id: restricted.id.clone(),
        membership: MembershipMode::Explicit,
        members: vec![first_id.clone(), second_id],
    });
    assert_eq!(request(excluded), receipt);
    assert!(matches!(
        channel(
            &registry,
            Some(&second),
            post(
                &restricted.id,
                "Agent with custom wake policy",
                PostIntent::Note,
            ),
        )
        .unwrap(),
        ChannelResponse::Posted { message, wake_count: 1, .. } if message.mentions == [first_id]
    ));
    assert!(matches!(
        channel(
            &registry,
            Some(&first),
            post(&restricted.id, "Holder note", PostIntent::Note),
        )
        .unwrap(),
        ChannelResponse::Posted { message, wake_count: 0, .. }
            if message.mentions.is_empty() && message.coordinator_addressee.is_none()
    ));
    user(&registry, &client, set(&workspace, None)).unwrap();
    assert!(matches!(
        request(post(&restricted.id, "Vacant with both members", PostIntent::Note)),
        ChannelResponse::Posted { message, wake_count: 2, .. } if message.mentions.is_empty()
    ));
}

#[test]
fn workspace_role_approval_fences_and_native_wakes() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let request = AgentRequest::RoleRequest { role: ROLE };
    let initial = agent(&registry, &first, request.clone());
    assert_eq!(initial["state"], "pending");
    assert_eq!(agent(&registry, &first, request.clone()), initial);
    registry.maintain_roles_at(Instant::now() + Duration::from_millis(APPROVAL_TIMEOUT_MS));
    assert_eq!(status(&registry, &first)["request"]["state"], "expired");

    let (a, mut a_stream) = registry.test_role_client();
    let (b, mut b_stream) = registry.test_role_client();
    let (read_only, _read_only_stream) = registry.test_role_client();
    activity(&registry, &a, true);
    activity(&registry, &b, true);
    activity(&registry, &read_only, false);
    assert!(user(&registry, &read_only, set(&workspace, Some(&first))).is_err());
    let pending = agent(&registry, &first, request.clone());
    assert_ne!(pending["request_id"], initial["request_id"]);
    assert_eq!(event(&mut b_stream), Some(RoleEventKind::Approvals));
    assert!(snapshot(&registry, &a).1.is_empty());
    assert!(snapshot(&registry, &read_only).1.is_empty());
    let prompt = snapshot(&registry, &b).1.pop().unwrap();
    let deny = approval(&prompt, false);
    assert!(user(&registry, &a, deny.clone()).is_err());
    user(&registry, &b, deny.clone()).unwrap();
    assert!(user(&registry, &b, deny).is_err());
    assert_eq!(status(&registry, &first)["request"]["state"], "denied");

    agent(&registry, &first, request.clone());
    let prompt = snapshot(&registry, &b).1.pop().unwrap();
    drop(b_stream);
    registry.detach_client(&b, "disconnected");
    assert_eq!(event(&mut a_stream), Some(RoleEventKind::Approvals));
    let reassigned = snapshot(&registry, &a).1.pop().unwrap();
    assert_eq!(reassigned.id, prompt.id);
    assert_eq!(
        reassigned.decision_generation,
        prompt.decision_generation + 1
    );
    assert_eq!(reassigned.expires_at_ms, prompt.expires_at_ms);
    assert!(user(&registry, &b, approval(&prompt, true)).is_err());

    let first_receiver = receiver(&registry, &first);
    let second_receiver = receiver(&registry, &second);
    let incumbent = grant(user(&registry, &a, set(&workspace, Some(&second))).unwrap());
    assert_eq!(incumbent.origin, RoleOrigin::Command);
    let wake = subscribe(&registry, &second, &second_receiver);
    assert_eq!(wake["role_wake"]["grant_id"], incumbent.id.0);
    assert_eq!(wake["role_wake"]["change"], "granted");
    assert_eq!(
        validate_wake(&registry, &second, &second_receiver, &wake)["current"],
        true
    );
    assert_eq!(
        settle_wake(&registry, &second, &second_receiver, &wake)["recorded"],
        true
    );
    assert!(user(&registry, &a, approval(&reassigned, true)).is_err());
    let prompt = snapshot(&registry, &a).1.pop().unwrap();
    assert_eq!(prompt.prior_holder.as_ref().unwrap().id, incumbent.id);
    assert_eq!(
        prompt.decision_generation,
        reassigned.decision_generation + 1
    );

    let database = rusqlite::Connection::open(root.path().join("state/channels.sqlite3")).unwrap();
    database.execute_batch("CREATE TRIGGER fail_role_prepare BEFORE INSERT ON role_threads BEGIN SELECT RAISE(ABORT,'durable preparation failed'); END;").unwrap();
    let (waiting, mut waiting_stream) = registry.test_role_client();
    std::thread::scope(|scope| {
        let (entered, preparing) = std::sync::mpsc::sync_channel(0);
        let (resume, release) = std::sync::mpsc::sync_channel(0);
        registry.inner.roles.pause_prepare(Arc::new(SpawnBarrier {
            entered,
            resume: Mutex::new(release),
        }));
        let decision = scope.spawn(|| user(&registry, &a, approval(&prompt, true)));
        preparing.recv_timeout(Duration::from_secs(5)).unwrap();
        activity(&registry, &waiting, true);
        activity(&registry, &a, true);
        activity(&registry, &waiting, true);
        resume.send(()).unwrap();
        while event(&mut waiting_stream) != Some(RoleEventKind::Approvals) {}
        let error = decision.join().unwrap().unwrap_err();
        assert!(
            error.to_string().contains("durable preparation failed"),
            "{error}"
        );
    });
    let (grants, mut prompts) = snapshot(&registry, &waiting);
    assert_eq!(grants, vec![incumbent.clone()]);
    let restored = prompts.pop().unwrap();
    assert_eq!(restored.id, prompt.id);
    assert_eq!(restored.decision_generation, prompt.decision_generation + 3);
    assert_eq!(restored.expires_at_ms, prompt.expires_at_ms);
    assert!(user(&registry, &waiting, approval(&prompt, false)).is_err());
    assert_eq!(status(&registry, &first)["request"]["state"], "pending");
    assert!(subscribe(&registry, &first, &first_receiver).is_null());
    database
        .execute_batch("DROP TRIGGER fail_role_prepare")
        .unwrap();

    let (one, two) = std::thread::scope(|scope| {
        let one = scope.spawn(|| user(&registry, &waiting, approval(&restored, true)));
        let two = scope.spawn(|| user(&registry, &waiting, approval(&restored, true)));
        (one.join().unwrap(), two.join().unwrap())
    });
    let current = match (one, two) {
        (Ok(result), Err(_)) | (Err(_), Ok(result)) => grant(result),
        (a, b) => panic!("racing decisions returned {a:?} and {b:?}"),
    };
    assert_eq!(current.origin, RoleOrigin::Approval);
    assert_ne!(current.channel_id, incumbent.channel_id);
    assert_eq!(status(&registry, &first)["request"]["state"], "approved");
    assert!(status(&registry, &second)["grant"].is_null());
    for (launch, receiver, change, id) in [
        (&first, &first_receiver, "granted", &current.id),
        (&second, &second_receiver, "revoked", &incumbent.id),
    ] {
        let next = subscribe(&registry, launch, receiver);
        assert_eq!(next["role_wake"]["grant_id"], id.0);
        assert_eq!(next["role_wake"]["change"], change);
        assert!(next.get("channel_wake").is_none());
        assert_eq!(
            validate_wake(&registry, launch, receiver, &next)["current"],
            true
        );
        assert_eq!(
            settle_wake(&registry, launch, receiver, &next)["recorded"],
            true
        );
        assert_eq!(
            validate_wake(&registry, launch, receiver, &next)["current"],
            false
        );
    }
}

#[test]
fn workspace_role_approval_fences_holder_and_attachment_aba() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let (owner, _owner_stream) = registry.test_role_client();
    let (other, _other_stream) = registry.test_role_client();
    activity(&registry, &owner, true);

    let request = AgentRequest::RoleRequest { role: ROLE };
    let receipt = agent(&registry, &first, request.clone());
    let original = snapshot(&registry, &owner).1.pop().unwrap();
    assert_eq!(original.decision_generation, 1);
    assert!(original.prior_holder.is_none());

    activity(&registry, &other, true);
    assert!(snapshot(&registry, &owner).1.is_empty());
    let away = snapshot(&registry, &other).1.pop().unwrap();
    assert_eq!(away.decision_generation, original.decision_generation + 1);
    activity(&registry, &owner, true);
    let back = snapshot(&registry, &owner).1.pop().unwrap();
    assert_eq!(back.decision_generation, original.decision_generation + 2);
    assert!(user(&registry, &owner, approval(&original, false)).is_err());

    activity(&registry, &owner, true);
    assert_eq!(
        snapshot(&registry, &owner).1.as_slice(),
        std::slice::from_ref(&back)
    );
    let holder = grant(user(&registry, &owner, set(&workspace, Some(&second))).unwrap());
    let occupied = snapshot(&registry, &owner).1.pop().unwrap();
    assert_eq!(occupied.decision_generation, back.decision_generation + 1);
    assert_eq!(occupied.prior_holder.unwrap().id, holder.id);
    user(&registry, &owner, set(&workspace, None)).unwrap();
    let vacant = snapshot(&registry, &owner).1.pop().unwrap();
    assert!(vacant.prior_holder.is_none());
    assert_eq!(vacant.decision_generation, back.decision_generation + 2);
    assert_eq!(vacant.id, original.id);
    assert_eq!(vacant.expires_at_ms, original.expires_at_ms);
    assert!(user(&registry, &owner, approval(&back, true)).is_err());
    assert_eq!(agent(&registry, &first, request), receipt);
    user(&registry, &owner, approval(&vacant, false)).unwrap();
    assert_eq!(status(&registry, &first)["request"]["state"], "denied");
}

#[test]
fn workspace_role_approval_requires_the_current_requester_binding() {
    let root = private_root();
    let (registry, _server, first, _second) = open_channel_pair(root.path());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let request = AgentRequest::RoleRequest { role: ROLE };
    agent(&registry, &first, request.clone());
    let old = snapshot(&registry, &client).1.pop().unwrap();
    assert_eq!(old.requester, binding(&first));

    let rebound = switch_conversation(&registry, &first);
    let error = user(&registry, &client, approval(&old, true))
        .unwrap_err()
        .to_string();
    assert!(error.contains("binding changed"), "{error}");
    agent(&registry, &rebound, request);
    let (grants, prompts) = snapshot(&registry, &client);
    assert!(grants.is_empty());
    assert_eq!(prompts.len(), 1);
    let current = &prompts[0];
    assert_ne!(current.id, old.id);
    assert_eq!(current.decision_generation, 1);
    assert_eq!(current.requester, binding(&rebound));
    let granted = grant(user(&registry, &client, approval(current, true)).unwrap());
    assert_eq!(granted.holder, current.requester);
    assert_eq!(status(&registry, &rebound)["request"]["state"], "approved");
}

#[test]
fn workspace_role_delegation_does_not_replay_or_share_private_history() {
    let root = private_root();
    let (registry, server, first, second) = open_channel_pair(root.path());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let ChannelResponse::Listed { channels, .. } = channel(
        &registry,
        None,
        ChannelRequest::List {
            workspace_id: workspace.clone(),
            after: None,
            limit: 10,
        },
    )
    .unwrap() else {
        panic!()
    };
    let desk = &channels.iter().find(|c| c.name == "#desk").unwrap().id;
    let before = agent_channel(
        &registry,
        &first,
        post(desk, "before grant", PostIntent::Note),
    )
    .unwrap();
    assert!(before["message"].get("role").is_none());
    let first_grant = grant(user(&registry, &client, set(&workspace, Some(&first))).unwrap());
    let public = agent_channel(
        &registry,
        &first,
        post(desk, "relay in tenure", PostIntent::Note),
    )
    .unwrap();
    let secret = agent_channel(
        &registry,
        &first,
        post(
            &first_grant.channel_id,
            "first tenure only",
            PostIntent::Note,
        ),
    )
    .unwrap();
    assert_eq!(public["message"]["role"]["grant_id"], first_grant.id.0);
    assert_eq!(
        read_agent(&registry, &second, desk, &public).unwrap()["current_delegation"],
        first_grant.id.0
    );
    assert!(read_agent(&registry, &second, &first_grant.channel_id, &secret).is_err());
    assert!(read_agent(&registry, &second, desk, &before).unwrap()["current_delegation"].is_null());

    let release = |id: &RoleGrantId| AgentRequest::RoleRelease {
        role: ROLE,
        grant_id: id.clone(),
    };
    assert!(agent_result(&registry, &second, release(&first_grant.id)).is_err());
    assert_eq!(
        agent(&registry, &first, release(&first_grant.id))["released"],
        true
    );
    let obsolete = read_agent(&registry, &second, desk, &public).unwrap();
    assert_eq!(obsolete["message"]["role"]["grant_id"], first_grant.id.0);
    assert!(obsolete["current_delegation"].is_null());
    assert!(read_agent(&registry, &first, &first_grant.channel_id, &secret).is_err());
    let second_grant = grant(user(&registry, &client, set(&workspace, Some(&first))).unwrap());
    assert_ne!(second_grant.id, first_grant.id);
    assert_ne!(second_grant.channel_id, first_grant.channel_id);
    assert!(agent_result(&registry, &first, release(&first_grant.id)).is_err());
    assert!(read_agent(&registry, &second, desk, &public).unwrap()["current_delegation"].is_null());
    assert!(read_agent(&registry, &first, &first_grant.channel_id, &secret).is_err());
    assert!(!status(&registry, &first)["grant"].is_null());

    let retired_post = agent_channel(
        &registry,
        &first,
        post(desk, "before retirement", PostIntent::Note),
    )
    .unwrap();
    assert_eq!(
        read_agent(&registry, &second, desk, &retired_post).unwrap()["current_delegation"],
        second_grant.id.0
    );
    launch_request(
        &registry,
        &first,
        Operation::HarnessEvent {
            launch_id: first.grant.launch_id.clone(),
            token: first.grant.token.clone(),
            event: CaptureEvent::End,
        },
    )
    .unwrap();
    assert!(snapshot(&registry, &client).0.is_empty());
    assert!(
        read_agent(&registry, &second, desk, &retired_post).unwrap()["current_delegation"]
            .is_null()
    );
    user(&registry, &client, set(&workspace, Some(&second))).unwrap();

    drop(server);
    drop(registry);
    let (reopened, _server) = open(root.path());
    let (client, _stream) = reopened.test_role_client();
    assert!(snapshot(&reopened, &client).0.is_empty());
    let ChannelResponse::History { messages, .. } =
        channel(&reopened, None, history(&first_grant.channel_id)).unwrap()
    else {
        panic!()
    };
    assert_eq!(messages[0].text, "first tenure only");
    assert!(messages[0].current_delegation.is_none());
}

#[test]
fn default_desk_agent_posts_wake_only_the_coordinator_without_a_mention() {
    let root = private_root();
    let (registry, _server, producer, coordinator) = open_channel_pair(root.path());
    let bystander = add_channel_peer(&registry, launch_spec(root.path(), "third", "third"));
    assign_fixture_coordinator(&registry, &coordinator);
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let desk = desk_channel(&registry, &workspace);
    let receivers =
        [&producer, &coordinator, &bystander].map(|launch| (launch, receiver(&registry, launch)));

    let ChannelResponse::Posted {
        message: request, ..
    } = channel(
        &registry,
        None,
        post(&desk, "please check this", PostIntent::Note),
    )
    .unwrap()
    else {
        panic!("expected the user post");
    };
    let coordinator_receiver = &receivers[1].1;
    let wake = subscribe(&registry, &coordinator, coordinator_receiver);
    settle_wake(&registry, &coordinator, coordinator_receiver, &wake);

    for (text, intent) in [
        ("here is the result", PostIntent::Report),
        ("which one do you want?", PostIntent::Question),
        ("for your information", PostIntent::Note),
    ] {
        let ChannelRequest::Post {
            channel_id,
            post: mut direct,
        } = post(&desk, text, intent)
        else {
            unreachable!()
        };
        direct.reply_to = Some(request.id.clone());
        let receipt = agent_channel(
            &registry,
            &producer,
            ChannelRequest::Post {
                channel_id,
                post: direct,
            },
        )
        .unwrap();
        assert_eq!(receipt["wake_count"], 1);
        assert_eq!(receipt["attention"], true);
        for (launch, receiver) in &receivers {
            let wake = subscribe(&registry, launch, receiver);
            if launch.grant.launch_id == coordinator.grant.launch_id {
                assert_eq!(
                    wake["channel_wake"]["addressed_message_id"],
                    receipt["message"]["id"]
                );
                settle_wake(&registry, launch, receiver, &wake);
            } else {
                assert!(wake.is_null(), "unexpected wake: {wake}");
            }
        }
    }
}

#[test]
fn channel_join_adds_only_the_approved_session() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let private = private_channel(&registry, "private", &[&first]);
    let member = binding(&first).participant_id;
    let (client, _stream) = registry.test_role_client();
    let (other, _other_stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let receiver = receiver(&registry, &second);
    let uses = [
        history(&private),
        ChannelRequest::ListMembers {
            channel_id: private.clone(),
            after: None,
            limit: 8,
        },
        post(&private, "hello", PostIntent::Note),
    ];
    let refused_everywhere = || {
        uses.iter()
            .all(|request| agent_channel(&registry, &second, request.clone()).is_err())
    };
    assert!(refused_everywhere());

    let request = AgentRequest::ChannelJoin {
        channel_id: private.clone(),
        reason: Some("to follow the release".into()),
    };
    let receipt = agent(&registry, &second, request.clone());
    let mut prompts = join_prompts(&registry, &client);
    let prompt = prompts.pop().unwrap();
    assert!(prompts.is_empty());
    assert_eq!(
        receipt,
        json!({
            "request_id": prompt.id,
            "state": "pending",
            "expires_at_ms": prompt.expires_at_ms,
            "channel_id": private,
        })
    );
    assert_eq!(prompt.requester, binding(&second));
    assert_eq!(prompt.channel_name, "private");
    assert_eq!(prompt.reason.as_deref(), Some("to follow the release"));
    assert_eq!(agent(&registry, &second, request.clone()), receipt);
    assert_eq!(
        join_prompts(&registry, &client),
        std::slice::from_ref(&prompt)
    );

    assert!(user(&registry, &other, answer(&prompt, true)).is_err());
    let stale = JoinApproval {
        decision_generation: prompt.decision_generation + 1,
        ..prompt.clone()
    };
    assert!(user(&registry, &client, answer(&stale, true)).is_err());
    assert_eq!(
        explicit_members(&registry, &private),
        std::slice::from_ref(&member)
    );
    assert!(refused_everywhere());

    assert_eq!(
        user(&registry, &client, answer(&prompt, true)).unwrap(),
        RoleResponse::Updated { grant: None }
    );
    for request in uses {
        agent_channel(&registry, &second, request).unwrap();
    }
    let mut expected = [member, binding(&second).participant_id];
    expected.sort_unstable();
    assert_eq!(explicit_members(&registry, &private), expected);
    assert_eq!(
        take_join_wake(&registry, &second, &receiver),
        json!({"workspace_id": workspace, "channel_id": private, "change": "joined"})
    );
    assert_eq!(
        agent(&registry, &second, request),
        json!({"state": "member", "channel_id": private})
    );
    assert!(join_prompts(&registry, &client).is_empty());
}

#[test]
fn channel_join_refusal_stands_for_the_session() {
    let root = private_root();
    let (registry, _server, _first, second) = open_channel_pair(root.path());
    let private = private_channel(&registry, "private", &[]);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let receiver = receiver(&registry, &second);
    let mut receipt = agent(&registry, &second, join(&private));
    let prompt = join_prompts(&registry, &client).pop().unwrap();
    user(&registry, &client, answer(&prompt, false)).unwrap();
    assert_eq!(
        take_join_wake(&registry, &second, &receiver)["change"],
        "refused"
    );
    receipt["state"] = "denied".into();
    assert_eq!(agent(&registry, &second, join(&private)), receipt);
    registry.role_launches_changed();
    registry.maintain_roles_at(Instant::now() + Duration::from_millis(APPROVAL_TIMEOUT_MS));
    assert_eq!(agent(&registry, &second, join(&private)), receipt);
    assert!(join_prompts(&registry, &client).is_empty());

    invite(&registry, &private, &second);
    assert_eq!(agent(&registry, &second, join(&private))["state"], "member");
    assert!(subscribe(&registry, &second, &receiver).is_null());

    let rebound = switch_conversation(&registry, &second);
    let renewed = agent(&registry, &rebound, join(&private));
    assert_eq!(renewed["state"], "pending");
    assert_ne!(renewed["request_id"], receipt["request_id"]);
    let prompts = join_prompts(&registry, &client);
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].requester, binding(&rebound));
}

#[test]
fn inviting_a_waiting_session_settles_its_request() {
    let root = private_root();
    let (registry, _server, _first, second) = open_channel_pair(root.path());
    let timeout = Duration::from_millis(APPROVAL_TIMEOUT_MS);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let receiver = receiver(&registry, &second);
    let invited = private_channel(&registry, "invited", &[]);
    agent(&registry, &second, join(&invited));
    let prompt = join_prompts(&registry, &client).pop().unwrap();
    invite(&registry, &invited, &second);
    assert!(join_prompts(&registry, &client).is_empty());
    assert!(user(&registry, &client, answer(&prompt, false)).is_err());
    assert_eq!(
        take_join_wake(&registry, &second, &receiver)["change"],
        "joined"
    );

    let racing = private_channel(&registry, "racing", &[]);
    let expired = agent(&registry, &second, join(&racing));
    registry.maintain_roles_at(Instant::now() + timeout);
    assert!(join_prompts(&registry, &client).is_empty());
    assert!(subscribe(&registry, &second, &receiver).is_null());
    let renewed = agent(&registry, &second, join(&racing));
    assert_eq!(renewed["state"], "pending");
    assert_ne!(renewed["request_id"], expired["request_id"]);
    assert_eq!(join_prompts(&registry, &client).len(), 1);

    let sent = Instant::now();
    registry.maintain_roles_at(sent + timeout);
    assert!(join_prompts(&registry, &client).is_empty());
    let settle = |sent| {
        registry
            .inner
            .channels
            .with_channel_store(&|| false, |store| {
                registry.settle_admitted_joins(store, &racing, sent);
                Ok(())
            })
            .unwrap();
    };
    settle(sent);
    assert!(subscribe(&registry, &second, &receiver).is_null());
    channels_db(root.path())
        .execute(
            "INSERT INTO members VALUES(?1,?2,?3)",
            rusqlite::params![
                racing.as_ref(),
                binding(&second).participant_id.as_ref(),
                registry.snapshot().unwrap().workspaces[0].id
            ],
        )
        .unwrap();
    settle(sent + timeout);
    assert!(subscribe(&registry, &second, &receiver).is_null());
    settle(sent);
    assert_eq!(
        take_join_wake(&registry, &second, &receiver)["change"],
        "joined"
    );
}

#[test]
fn a_membership_change_settles_requests_of_the_sessions_it_admits() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let receiver = receiver(&registry, &second);
    let set = |id: &ChannelId, membership, members| {
        channel(
            &registry,
            None,
            ChannelRequest::SetMembership {
                channel_id: id.clone(),
                membership,
                members,
            },
        )
        .unwrap();
    };
    let member = binding(&second).participant_id;
    let private = private_channel(&registry, "private", &[]);
    for (membership, members) in [
        (MembershipMode::WorkspaceWide, vec![]),
        (MembershipMode::Explicit, vec![member]),
    ] {
        assert_eq!(
            agent(&registry, &second, join(&private))["state"],
            "pending"
        );
        let prompt = join_prompts(&registry, &client).pop().unwrap();
        set(
            &private,
            MembershipMode::Explicit,
            vec![binding(&first).participant_id],
        );
        assert_eq!(
            join_prompts(&registry, &client),
            std::slice::from_ref(&prompt)
        );
        assert!(subscribe(&registry, &second, &receiver).is_null());

        set(&private, membership, members.clone());
        assert!(join_prompts(&registry, &client).is_empty());
        for approve in [false, true] {
            assert!(user(&registry, &client, answer(&prompt, approve)).is_err());
        }
        assert_eq!(
            take_join_wake(&registry, &second, &receiver)["change"],
            "joined"
        );
        assert_eq!(explicit_members(&registry, &private), members);
        set(&private, MembershipMode::Explicit, vec![]);
    }
    assert_eq!(
        agent(&registry, &second, join(&private))["state"],
        "pending"
    );
}

#[test]
fn join_and_role_requests_do_not_crowd_each_other() {
    let root = private_root();
    let (registry, _server, _first, second) = open_channel_pair(root.path());
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    let channels: Vec<_> = (0..5)
        .map(|n| private_channel(&registry, &format!("private {n}"), &[]))
        .collect();
    for channel in &channels[..4] {
        agent(&registry, &second, join(channel));
    }
    let error = agent_result(&registry, &second, join(&channels[4])).unwrap_err();
    assert_eq!(
        error.to_string(),
        "this session already has 4 open join requests; wait for the user's answers"
    );
    let role = agent(&registry, &second, AgentRequest::RoleRequest { role: ROLE });
    assert_eq!(role["state"], "pending");
    assert_eq!(status(&registry, &second)["request"], role);

    let joins = join_prompts(&registry, &client);
    assert_eq!(joins.len(), 4);
    let mut roles = snapshot(&registry, &client).1;
    let prompt = roles.pop().unwrap();
    assert!(roles.is_empty());
    grant(user(&registry, &client, approval(&prompt, true)).unwrap());
    assert_eq!(join_prompts(&registry, &client), joins);
    let request = &status(&registry, &second)["request"];
    assert_eq!(request["request_id"], role["request_id"]);
    assert_eq!(request["state"], "approved");
}

#[test]
fn session_changes_drop_join_requests_and_queued_wakes() {
    let root = private_root();
    let (registry, _server, first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let private = private_channel(&registry, "private", &[]);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);

    agent(&registry, &second, join(&private));
    let prompt = join_prompts(&registry, &client).pop().unwrap();
    user(&registry, &client, answer(&prompt, true)).unwrap();
    grant(user(&registry, &client, set(&workspace, Some(&second))).unwrap());
    let rebound = switch_conversation(&registry, &second);
    let receiver = receiver(&registry, &rebound);
    let wake = subscribe(&registry, &rebound, &receiver);
    assert_eq!(wake["role_wake"]["change"], "granted");
    settle_wake(&registry, &rebound, &receiver, &wake);
    assert!(subscribe(&registry, &rebound, &receiver).is_null());

    agent(&registry, &first, join(&private));
    let prompt = join_prompts(&registry, &client).pop().unwrap();
    let members = explicit_members(&registry, &private);
    send(
        &registry,
        Operation::PaneTerminate {
            pane_id: first.grant.pane_id,
        },
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while !join_prompts(&registry, &client).is_empty() {
        assert!(
            Instant::now() < deadline,
            "an exited launch kept its join prompt"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(user(&registry, &client, answer(&prompt, true)).is_err());
    assert_eq!(explicit_members(&registry, &private), members);
}

#[test]
fn failed_join_keeps_the_request_open() {
    let root = private_root();
    let (registry, _server, _first, second) = open_channel_pair(root.path());
    let workspace = registry.snapshot().unwrap().workspaces.remove(0).id;
    let private = private_channel(&registry, "private", &[]);
    let (client, _stream) = registry.test_role_client();
    activity(&registry, &client, true);
    agent(&registry, &second, join(&private));
    let prompt = join_prompts(&registry, &client).pop().unwrap();
    channels_db(root.path())
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?3)
             INSERT INTO members SELECT ?1,'filler-'||i,?2 FROM n",
            rusqlite::params![
                private.as_ref(),
                workspace,
                bkpr_protocol::channels::MAX_MEMBERS
            ],
        )
        .unwrap();

    let error = user(&registry, &client, answer(&prompt, true)).unwrap_err();
    assert_eq!(error.to_string(), "channel member limit reached");
    let restored = join_prompts(&registry, &client).pop().unwrap();
    assert_eq!(restored.id, prompt.id);
    assert_eq!(restored.expires_at_ms, prompt.expires_at_ms);
    user(&registry, &client, answer(&restored, false)).unwrap();
    assert_eq!(agent(&registry, &second, join(&private))["state"], "denied");
}
