//! Forge transitions reach only the managed agents working on them, through a real
//! daemon, an owned `gh` stand-in and authenticated agent processes.
use super::*;
use bkpr_protocol::{
    AgentReceiverMode, AgentRequest, AgentWakeOutcome, Payload,
    channels::{
        ChannelId, ChannelMentionBinding, ChannelRequest, ChannelResponse, ParticipantKind,
    },
    roles::{RoleRequest, WorkspaceRole},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write};

const MARKER: &str = "owned-event-agent";

fn write_atomic(path: &Path, value: &Value) {
    let staged = path.with_extension("tmp");
    fs::write(&staged, serde_json::to_vec(value).unwrap()).unwrap();
    fs::rename(staged, path).unwrap();
}

fn until<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn events_history() -> ChannelRequest {
    ChannelRequest::History {
        channel_id: ChannelId("#events".into()),
        before: None,
        after: None,
        limit: 10,
        supports_file_attachments: true,
        supports_attachment_spans: true,
        supports_events: true,
        supports_questions: false,
    }
}

/// A managed agent that records every native wake it is given, then on request what it
/// can read in `#events`.
#[test]
#[ignore = "owned PTY fixture; requires its private HOME marker"]
fn owned_event_agent_fixture() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let conversation = fs::read_to_string(home.join(MARKER)).unwrap();
    let failure = home.join("panic");
    std::panic::set_hook(Box::new(move |panic| {
        let _ = fs::write(&failure, panic.to_string());
    }));
    let socket = PathBuf::from(std::env::var_os("BKPR_SOCKET").unwrap());
    let begin = request(
        &socket,
        Operation::HarnessBegin {
            kind: HarnessKind::Omp,
        },
    )
    .unwrap();
    assert!(begin.ok, "{:?}", begin.error);
    let grant: CaptureGrant =
        serde_json::from_value(begin.result.unwrap().into_json().unwrap()).unwrap();
    let _native = NativeFixtureChild(
        Command::new(home.join("native/omp"))
            .args(["-c", "printf ready > \"$HOME/native-ready\"; read gate"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for(&home.join("native-ready"), b"ready");
    let bind = request(
        &socket,
        Operation::HarnessEvent {
            launch_id: grant.launch_id.clone(),
            token: grant.token.clone(),
            event: CaptureEvent::Bind {
                conversation_id: conversation.clone(),
                source: ConversationSource::OmpExtension,
                expected_revision: None,
            },
        },
    )
    .unwrap();
    assert!(bind.ok, "{:?}", bind.error);
    let agent = |request: AgentRequest| {
        control(
            &socket,
            Operation::Agent {
                launch_id: grant.launch_id.clone(),
                token: grant.token.clone(),
                guard: None,
                request,
            },
        )
    };
    let receiver = agent(AgentRequest::ReceiverRegister {
        session_id: conversation,
        mode: AgentReceiverMode::ActiveTurn,
        pid: std::process::id(),
    })["receiver_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut wakes = Vec::new();
    write_atomic(&home.join("wakes.json"), &json!(wakes));
    let mut reported = String::new();
    let mut measured = String::new();
    loop {
        // Its own terminal status, as a native harness reports it.
        if let Ok(status) = fs::read_to_string(home.join("status"))
            && status != reported
        {
            let mut terminal = std::io::stdout();
            write!(terminal, "\x1b]7501;{status}:app=omp\x07").unwrap();
            terminal.flush().unwrap();
            reported = status;
        }
        // Its account's usage, as a native harness extension reports it.
        if let Ok(report) = fs::read_to_string(home.join("usage"))
            && report != measured
        {
            let response = request(
                &socket,
                Operation::HarnessUsage {
                    launch_id: grant.launch_id.clone(),
                    token: grant.token.clone(),
                    report: serde_json::from_str(&report).unwrap(),
                },
            )
            .unwrap();
            assert!(response.ok, "{:?}", response.error);
            fs::write(home.join("measured"), &report).unwrap();
            measured = report;
        }
        if home.join("read").exists() && !home.join("history.json").exists() {
            let history = agent(AgentRequest::Channels {
                request: Box::new(events_history()),
            });
            write_atomic(&home.join("history.json"), &history);
        }
        let notification = agent(AgentRequest::ReceiverSubscribe {
            receiver_id: receiver.clone(),
            wait_ms: 200,
        })["notification"]
            .take();
        if notification.is_null() {
            continue;
        }
        let id = notification["notification_id"].as_str().unwrap().to_owned();
        // Becoming Coordinator wakes it too, without a channel batch.
        if notification["role_wake"].is_null() {
            wakes.push(agent(AgentRequest::ChannelWake {
                batch_id: id.clone(),
                max_body_bytes: Some(4096),
                include_source: false,
            }));
        }
        agent(AgentRequest::WakeOutcome {
            receiver_id: receiver.clone(),
            notification_id: id,
            generation: notification["generation"].as_u64().unwrap(),
            outcome: AgentWakeOutcome::Unknown {
                reason: "fixture".into(),
            },
        });
        let history = agent(AgentRequest::Channels {
            request: Box::new(events_history()),
        });
        let seen: BTreeMap<_, _> = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry.get("message").unwrap_or(entry))
            .map(|message| (message["id"].clone(), message["event"]["kind"].clone()))
            .map(|(id, kind)| (id.as_str().unwrap().to_owned(), kind))
            .collect();
        write_atomic(&home.join("seen.json"), &json!(seen));
        write_atomic(&home.join("wakes.json"), &json!(wakes));
    }
}

struct Agent {
    home: PathBuf,
    cwd: PathBuf,
}

impl Agent {
    fn new(fixture: &Fixture, name: &str, cwd: &Path) -> (Self, PaneSpawnSpec) {
        let home = fixture._root.path().join(name);
        fs::create_dir_all(home.join("native")).unwrap();
        fs::write(home.join(".bkpr-native-home"), b"").unwrap();
        fs::write(home.join(MARKER), format!("conversation-{name}")).unwrap();
        fs::copy("/bin/sh", home.join("native/omp")).unwrap();
        let executable = home.join("omp");
        std::os::unix::fs::symlink(&fixture.utility, &executable).unwrap();
        let mut spec = sleeping_spec(fixture);
        spec.argv = [
            executable.to_str().unwrap(),
            "run",
            "omp",
            "--ignored",
            "--exact",
            "events::owned_event_agent_fixture",
            "--nocapture",
        ]
        .map(String::from)
        .to_vec();
        spec.title = Some(name.into());
        spec.home = home.clone();
        spec.cwd = cwd.to_owned();
        (
            Self {
                home,
                cwd: cwd.to_owned(),
            },
            spec,
        )
    }

    fn json(&self, name: &str) -> Option<Value> {
        if let Ok(panic) = fs::read_to_string(self.home.join("panic")) {
            panic!("agent failed: {panic}");
        }
        serde_json::from_slice(&fs::read(self.home.join(name)).ok()?).ok()
    }

    fn wakes(&self) -> Vec<Value> {
        self.json("wakes.json")
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default()
    }

    /// Kinds of the events behind its wakes, oldest first.
    fn woken_by(&self) -> Vec<String> {
        let mut messages: Vec<_> = self
            .wakes()
            .iter()
            .flat_map(|wake| wake["messages"].as_array().unwrap().clone())
            .map(|message| {
                (
                    message["sequence"].as_u64().unwrap(),
                    message["id"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        messages.sort();
        messages.dedup();
        let kinds: BTreeMap<String, String> = self
            .json("seen.json")
            .and_then(|seen| serde_json::from_value(seen).ok())
            .unwrap_or_default();
        messages
            .into_iter()
            .filter_map(|(_, id)| kinds.get(&id).cloned())
            .collect()
    }

    fn report(&self, status: &str) {
        let staged = self.home.join("status.tmp");
        fs::write(&staged, status).unwrap();
        fs::rename(staged, self.home.join("status")).unwrap();
    }

    fn history(&self) -> Value {
        fs::write(self.home.join("read"), b"").unwrap();
        until("agent history", || self.json("history.json"))
    }
}

fn checkout(fixture: &Fixture, name: &str, branch: &str) -> PathBuf {
    let path = fixture.cwd.join(name);
    fs::create_dir(&path).unwrap();
    for args in [
        &["init", "-q", "-b", branch][..],
        &["commit", "-q", "--allow-empty", "-m", "fixture"],
        &["remote", "add", "origin", "https://github.com/owner/repo"],
    ] {
        let output = Command::new("git")
            .current_dir(&path)
            .args(["-c", "user.name=Fixture"])
            .args(["-c", "user.email=fixture@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    fs::canonicalize(path).unwrap()
}

/// Set what the `gh` stand-in answers in one checkout.
fn answer(checkout: &Path, data: Value) {
    let mut data = data;
    data["rateLimit"] = json!({"cost":1,"remaining":5000});
    write_atomic(&checkout.with_extension("json"), &json!({ "data": data }));
}

fn open_request(branch: &str, number: u64, check: Value) -> Value {
    json!({"r0":{
        "object":{"target":{"oid":"published",
            "checkSuites":{"nodes":[{
                "status":if check["status"] == "COMPLETED" { "COMPLETED" } else { "IN_PROGRESS" },
                "checkRuns":{"totalCount":1}}],"pageInfo":{"hasNextPage":false}},
            "statusCheckRollup":{"contexts":{
            "nodes":[check],"pageInfo":{"hasNextPage":false}}}}},
        "b0":{"associatedPullRequests":{"nodes":[{
            "number":number,"title":format!("Change {number}"),"state":"OPEN","isDraft":false,
            "url":format!("https://github.com/owner/repo/pull/{number}"),
            "updatedAt":"2026-10-13T12:00:00Z","headRefOid":"published","headRefName":branch,
            "headRepository":{"nameWithOwner":"owner/repo"},"baseRefName":"main",
            "baseRefOid":"a".repeat(40),
            "repository":{"nameWithOwner":"owner/repo","url":"https://github.com/owner/repo"}
        }],"pageInfo":{"hasNextPage":false}}},
        "c0":{"nodes":[]}
    }})
}

fn job(status: &str, conclusion: Value) -> Value {
    json!({"__typename":"CheckRun","id":"CR_1","name":"test","status":status,
        "conclusion":conclusion,"detailsUrl":"https://github.com/owner/repo/actions/runs/1/job/2"})
}

fn refresh(daemon: &Daemon, agent: &Agent) {
    let pane = daemon
        .snapshot()
        .panes
        .into_iter()
        .find(|pane| pane.cwd == agent.cwd)
        .unwrap();
    let project = pane.project.unwrap();
    let ci = project.ci.unwrap();
    daemon.send(Operation::CiRefresh {
        target: bkpr_protocol::CiRefreshTarget {
            pane_id: pane.id,
            cwd: project.cwd,
            repository: ci.repository,
            head_sha: ci.head_sha,
            local_head_sha: ci.local_head_sha,
            checked_ref: ci.checked_ref,
        },
    });
}

fn event_kinds(history: &Value) -> Vec<String> {
    history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let message = entry.get("message").unwrap_or(entry);
            message["event"]["kind"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn start(fixture: &Fixture, bin: &Path) -> Daemon {
    let mut command = fixture.host_command();
    let path = std::env::var_os("PATH").unwrap();
    command.env(
        "PATH",
        std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)))
            .unwrap(),
    );
    let daemon = Daemon {
        child: command.spawn().unwrap(),
        socket: fixture.socket.clone(),
        host_socket: fixture.host_socket(),
    };
    until("host daemon", || {
        request(&daemon.host_socket, Operation::DaemonInfo)
            .is_ok_and(|response| response.ok)
            .then_some(())
    });
    daemon
}

fn open_window(daemon: &Daemon, workspace: &str, spec: &PaneSpawnSpec) {
    // Live metadata may advance the revision between the snapshot and the request.
    until("agent window", || {
        let expected_revision = daemon.snapshot().workspaces.remove(0).revision;
        let created = request(
            &daemon.socket,
            Operation::WindowCreate {
                workspace_id: workspace.to_owned(),
                expected_revision,
                name: None,
                spec: spec.clone(),
            },
        )
        .unwrap();
        created.ok.then_some(())
    });
}

/// Make an agent the Coordinator of the workspace that has this channel.
fn appoint(
    daemon: &Daemon,
    socket: &Path,
    authority: &bkpr_protocol::ClientAuthority,
    channel_id: ChannelId,
    coordinator: &Agent,
) {
    let name = coordinator.home.file_name().unwrap().to_str().unwrap();
    let workspace = daemon
        .snapshot()
        .panes
        .into_iter()
        .find(|pane| pane.cwd == coordinator.cwd)
        .and_then(|pane| pane.workspace_id)
        .unwrap();
    let response = |request| match request_channels(socket, authority, request).result {
        Some(Payload::Channels(response)) => response,
        other => panic!("expected channel response: {other:?}"),
    };
    let ChannelResponse::Members { participants, .. } = response(ChannelRequest::ListMembers {
        channel_id,
        after: None,
        limit: 16,
    }) else {
        panic!("expected members");
    };
    let launch_id = daemon
        .snapshot()
        .panes
        .into_iter()
        .find(|pane| pane.cwd == coordinator.cwd)
        .and_then(|pane| pane.harness?.managed)
        .unwrap()
        .launch_id;
    for role_request in [
        RoleRequest::Activity { eligible: true },
        RoleRequest::Set {
            workspace_id: workspace.clone(),
            role: WorkspaceRole::Coordinator,
            target: Some(ChannelMentionBinding {
                participant_id: participants
                    .into_iter()
                    .find(|participant| participant.display_name == name)
                    .unwrap()
                    .id,
                launch_id,
                binding_generation: 1,
            }),
        },
    ] {
        let response = request(
            socket,
            as_channel_client(
                authority,
                Operation::Roles {
                    request: role_request,
                },
            ),
        )
        .unwrap();
        assert!(response.ok, "{:?}", response.error);
    }
}

#[test]
fn forge_events_wake_only_agents_working_on_the_exact_pull_request() {
    let fixture = Fixture::new();
    let bin = fixture._root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // Never the real CLI: answers from a file beside the directory it is run in.
    let gh = bin.join("gh");
    fs::write(
        &gh,
        "#!/bin/sh\ncat >> \"$0.queries\"; echo >> \"$0.queries\"\nprintf 'HTTP/2.0 200 OK\\r\\n\\r\\n'; cat \"$(pwd -P).json\"\n",
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();

    let topic = checkout(&fixture, "topic", "topic");
    let other = checkout(&fixture, "other", "other");
    let clone = checkout(&fixture, "clone", "topic");
    let plain = fixture.cwd.join("plain");
    fs::create_dir(&plain).unwrap();
    let running = || job("IN_PROGRESS", Value::Null);
    answer(&topic, open_request("topic", 12, running()));
    answer(&clone, open_request("topic", 12, running()));
    answer(&other, open_request("other", 99, running()));

    let (author, author_spec) = Agent::new(&fixture, "author", &topic);
    let (sibling, sibling_spec) = Agent::new(&fixture, "sibling", &topic);
    let (unrelated, unrelated_spec) = Agent::new(&fixture, "unrelated", &other);
    let (stranger, stranger_spec) = Agent::new(&fixture, "stranger", &plain);
    let (elsewhere, elsewhere_spec) = Agent::new(&fixture, "elsewhere", &clone);

    let mut daemon = start(&fixture, &bin);
    let endpoint = daemon.open(bkpr_protocol::DEFAULT_SESSION_NAME, Some(author_spec));
    let workspace = daemon.snapshot().workspaces.remove(0).id;
    for spec in [sibling_spec, unrelated_spec, stranger_spec] {
        open_window(&daemon, &workspace, &spec);
    }
    let second = daemon.send(Operation::WorkspaceCreate {
        name: Some("elsewhere".into()),
        initial: Some(elsewhere_spec),
    })["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let agents = [&author, &sibling, &unrelated, &stranger, &elsewhere];
    for agent in agents {
        until("agent receiver", || agent.json("wakes.json"));
    }
    until("first observations", || {
        let snapshot = daemon.snapshot();
        [&topic, &other, &clone]
            .iter()
            .all(|cwd| {
                snapshot.panes.iter().any(|pane| {
                    pane.cwd == **cwd
                        && pane
                            .project
                            .as_ref()
                            .and_then(|project| project.ci.as_ref())
                            .is_some_and(|ci| ci.change_request.is_some())
                })
            })
            .then_some(())
    });
    assert!(agents.iter().all(|agent| agent.wakes().is_empty()));

    // The job fails, and is then observed again unchanged from both checkouts.
    let failed = open_request("topic", 12, job("COMPLETED", json!("FAILURE")));
    answer(&topic, failed.clone());
    answer(&clone, failed);
    refresh(&daemon, &author);
    let failure = ["ci.job_failed", "ci.finished"];
    until("job failure wakes", || {
        (author.woken_by() == failure && sibling.woken_by() == failure).then_some(())
    });
    refresh(&daemon, &elsewhere);
    until("second workspace wake", || {
        (elsewhere.woken_by() == failure).then_some(())
    });

    // Only the success counts among the results of the next attempt.
    let mut passed = open_request("topic", 12, job("COMPLETED", json!("SUCCESS")));
    let checks = &mut passed["r0"]["object"]["target"]["statusCheckRollup"]["contexts"]["nodes"];
    checks[0]["id"] = json!("CR_2");
    for conclusion in ["SKIPPED", "NEUTRAL", "CANCELLED"] {
        let mut other = job("COMPLETED", json!(conclusion));
        other["id"] = json!(conclusion);
        checks.as_array_mut().unwrap().push(other);
    }
    answer(&topic, passed);
    refresh(&daemon, &author);
    // The job that passed is only recorded: one summary wakes them for the whole run.
    let finished = ["ci.job_failed", "ci.finished", "ci.finished"];
    until("CI summary wakes", || {
        (author.woken_by() == finished && sibling.woken_by() == finished).then_some(())
    });

    // Merged with its branch deleted, so only the exact lookup still reports it.
    let merged = json!({
        "r0":{"object":null,"b0":null,"c0":{"nodes":[]}},
        "p0":{"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
            "title":"Change 12, retargeted","url":"https://github.com/owner/repo/pull/12",
            "baseRefName":"release","repository":{"nameWithOwner":"owner/repo"}}}
    });
    answer(&topic, merged);
    refresh(&daemon, &author);
    let merged = [&finished[..], &["pull_request.merged"]].concat();
    until("merge wakes", || {
        (author.woken_by() == merged && sibling.woken_by() == merged).then_some(())
    });

    // Closed instead, on the other request.
    let mut closed = open_request("other", 99, running());
    closed["r0"]["b0"]["associatedPullRequests"]["nodes"] = json!([]);
    closed["p0"] = json!({"pullRequest":{"number":99,"state":"CLOSED","isDraft":false,
        "closedAt":"2026-10-13T13:00:00Z","title":"Change 99",
        "url":"https://github.com/owner/repo/pull/99","baseRefName":"main",
        "repository":{"nameWithOwner":"owner/repo"}}});
    answer(&other, closed);
    refresh(&daemon, &unrelated);
    until("closure wake", || {
        (unrelated.woken_by() == ["pull_request.closed"]).then_some(())
    });

    // An agent's own trouble reaches the Coordinator, not its neighbors.
    let (_lifetime, authority) = register_channel_client(&endpoint);
    activate_channel_client(&endpoint, &authority);
    let channels = |request: ChannelRequest| {
        let response = request_channels(&endpoint.socket, &authority, request);
        assert!(response.ok, "{:?}", response.error);
        let Some(Payload::Channels(response)) = response.result else {
            panic!("expected channel response");
        };
        response
    };
    let events_channel = |workspace: &str| {
        let ChannelResponse::Listed {
            channels: listed, ..
        } = channels(ChannelRequest::List {
            workspace_id: workspace.to_owned(),
            after: None,
            limit: 8,
        })
        else {
            panic!("expected channel list");
        };
        assert!(listed.iter().all(|channel| !channel.unread_attention));
        listed
            .into_iter()
            .find(|channel| channel.name == "#events")
            .unwrap()
            .id
    };
    let coordinator = &stranger;
    let channel_id = events_channel(&workspace);
    appoint(
        &daemon,
        &endpoint.socket,
        &authority,
        channel_id,
        coordinator,
    );
    author.report("state=working");
    author.report("state=blocked:kind=permission");
    until("blocked agent wake", || {
        (coordinator.woken_by() == ["agent.blocked"]).then_some(())
    });
    // Its own trouble is only recorded.
    coordinator.report("state=error");
    author.report("state=error");
    until("failed agent wake", || {
        (coordinator.woken_by() == ["agent.blocked", "agent.failed"]).then_some(())
    });
    assert_eq!(author.woken_by(), merged);
    assert_eq!(sibling.woken_by(), merged);

    // Every member can read the record, including agents it did not wake.
    let kinds = event_kinds(&stranger.history());
    for (kind, count) in [
        ("ci.job_failed", 1),
        ("ci.job_passed", 1),
        ("ci.finished", 2),
        ("pull_request.merged", 1),
        ("pull_request.closed", 1),
        ("agent.blocked", 1),
        ("agent.failed", 2),
    ] {
        let recorded = kinds.iter().filter(|recorded| *recorded == kind).count();
        assert_eq!(recorded, count, "{kind} in {kinds:?}");
    }
    assert_eq!(kinds.len(), 9, "{kinds:?}");
    assert_eq!(event_kinds(&elsewhere.history()).len(), 2);
    assert_eq!(elsewhere.woken_by(), failure);
    for wake in author.wakes() {
        assert_eq!(
            wake["post"]["message"]["author"]["kind"], "system",
            "{wake}"
        );
        assert_eq!(wake["messages"][0]["addressed"], true);
    }
    let queries = fs::read_to_string(bin.join("gh.queries")).unwrap();
    assert!(queries.contains("pullRequest(number:12)"));

    // The user sees who published it and has nothing unread to attend to.
    let mut transcript = String::new();
    for workspace_id in [workspace, second] {
        let channel_id = events_channel(&workspace_id);
        let ChannelRequest::History {
            before,
            after,
            limit,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
            supports_questions: false,
            ..
        } = events_history()
        else {
            unreachable!()
        };
        let ChannelResponse::History { mut messages, .. } = channels(ChannelRequest::History {
            channel_id,
            before,
            after,
            limit,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
            supports_questions: false,
        }) else {
            panic!("expected event history");
        };
        messages.sort_by_key(|entry| entry.message.sequence);
        for entry in messages {
            assert_eq!(entry.message.author.kind, ParticipantKind::System);
            transcript.push_str(&format!(
                "--- {workspace_id} #{} {} mentions={}\n{}\n\n",
                entry.message.sequence,
                entry.message.author.display_name,
                entry.message.mentions.len(),
                entry.text
            ));
        }
    }
    println!("{transcript}");
    assert!(
        transcript.contains("merged** into `release`\n\n[owner/repo#12 · Change 12, retargeted]")
    );
    drop(_lifetime);
    daemon.shutdown_host();
}

fn request_channels(
    socket: &Path,
    authority: &bkpr_protocol::ClientAuthority,
    channel_request: ChannelRequest,
) -> Response {
    request(
        socket,
        as_channel_client(
            authority,
            Operation::Channels {
                request: channel_request,
            },
        ),
    )
    .unwrap()
}

fn unix_ms() -> u64 {
    let now = std::time::SystemTime::now();
    let elapsed = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    u64::try_from(elapsed.as_millis()).unwrap()
}

const FIVE_HOURS: u64 = 18_000_000;

/// Report one account's five-hour window. Returns once the daemon accepted it.
fn measure(agent: &Agent, account: (&str, &str), used: f64, at_ms: u64, resets_at_ms: u64) {
    let (provider, account) = account;
    // No name stands for a report without a native account ID.
    let account = (!account.is_empty()).then_some(account);
    let previous = agent.json("usage").map(|report| report["sequence"].clone());
    let sequence = previous.and_then(|it| it.as_u64()).unwrap_or(0) + 1;
    let report = json!({
        "sequence": sequence,
        "accounts": [{
            "account": {"provider_id":provider,"provider_name":"Provider",
                "account_id":account,"account_label":"owner@example.invalid","local_id":"1"},
            "observed_at_ms": at_ms,
            "observation": {"state":"available","source_at_ms":at_ms,"windows":[{
                "id":"anthropic:5h","label":"5 hours","unit":{"kind":"fraction"},"used":used,
                "remaining":null,"limit":null,"resets_at_ms":resets_at_ms,
                "duration_seconds":FIVE_HOURS / 1000}]}
        }],
        "active": [{"provider_id":provider,"account_id":account,"local_id":"1"}],
    });
    write_atomic(&agent.home.join("usage"), &report);
    let sent = fs::read(agent.home.join("usage")).unwrap();
    until("accepted usage", || {
        (fs::read(agent.home.join("measured")).ok()? == sent).then_some(())
    });
}

#[test]
fn usage_events_wake_the_coordinator_and_agents_working_on_the_account() {
    let fixture = Fixture::new();
    let bin = fixture._root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut agents = Vec::new();
    let mut specs = Vec::new();
    for name in ["lead", "busy", "resting", "unknown", "other"] {
        let cwd = fixture.cwd.join(name);
        fs::create_dir(&cwd).unwrap();
        let (agent, spec) = Agent::new(&fixture, name, &fs::canonicalize(cwd).unwrap());
        agents.push(agent);
        specs.push(spec);
    }
    let mut daemon = start(&fixture, &bin);
    let mut specs = specs.into_iter();
    let endpoint = daemon.open(bkpr_protocol::DEFAULT_SESSION_NAME, specs.next());
    let workspace = daemon.snapshot().workspaces.remove(0).id;
    for spec in specs {
        open_window(&daemon, &workspace, &spec);
    }
    for agent in &agents {
        until("agent receiver", || agent.json("wakes.json"));
    }
    let [lead, busy, resting, unknown, other] = agents.as_slice() else {
        unreachable!()
    };
    let (_lifetime, authority) = register_channel_client(&endpoint);
    activate_channel_client(&endpoint, &authority);
    let channels = |request| match request_channels(&endpoint.socket, &authority, request) {
        Response {
            result: Some(Payload::Channels(response)),
            ..
        } => response,
        other => panic!("expected channel response: {other:?}"),
    };
    let ChannelResponse::Listed {
        channels: listed, ..
    } = channels(ChannelRequest::List {
        workspace_id: workspace,
        after: None,
        limit: 8,
    })
    else {
        panic!("expected channel list");
    };
    let channel_id = listed
        .into_iter()
        .find(|channel| channel.name == "#events")
        .unwrap()
        .id;
    // The user's typed history, oldest first.
    let history = || {
        let ChannelResponse::History { mut messages, .. } = channels(ChannelRequest::History {
            channel_id: channel_id.clone(),
            before: None,
            after: None,
            limit: 16,
            supports_file_attachments: true,
            supports_attachment_spans: true,
            supports_events: true,
            supports_questions: false,
        }) else {
            panic!("expected event history");
        };
        messages.sort_by_key(|entry| entry.message.sequence);
        messages
            .into_iter()
            .map(|entry| (entry.message.event.unwrap().kind, entry.text))
            .collect::<Vec<_>>()
    };
    let recorded = |count| {
        until("recorded events", || {
            let events = history();
            (events.len() == count).then_some(events)
        })
    };

    lead.report("state=idle");
    busy.report("state=working");
    resting.report("state=idle");
    other.report("state=working");
    until("agent statuses", || {
        let panes = daemon.snapshot().panes;
        let reported = panes.iter().filter(|pane| pane.harness_status.is_some());
        (reported.count() == 4).then_some(())
    });

    // Every time below is in the past, so nothing here waits for one.
    let now = unix_ms();
    let elapsed = now - 120_000;
    let long_provider = "p".repeat(256);
    let unheard = (long_provider.as_str(), "unheard");
    measure(other, unheard, 0.4, now - 600_000, now + 3_600_000);
    // The provider moves the reset to a time that has already passed.
    measure(other, unheard, 0.4, now - 500_000, elapsed);
    // Due, but without a Coordinator to hear it.
    let events = recorded(1);
    assert_eq!(events[0].0, "usage.reset_due");
    // Both agents share one row in the Usage Summary, without a verified account.
    let assumed = ("opencode-go", "");
    let reset = now + FIVE_HOURS / 2;
    measure(busy, assumed, 0.4, now - 600_000, reset);
    measure(unknown, assumed, 0.6, now - 590_000, reset);
    recorded(2);
    appoint(
        &daemon,
        &endpoint.socket,
        &authority,
        channel_id.clone(),
        lead,
    );
    measure(other, unheard, 0.0, now - 50_000, elapsed + FIVE_HOURS);
    let mut woken = vec!["usage.reset"];
    until("reset wake", || (lead.woken_by() == woken).then_some(()));

    // Heard as due, so the confirmation is only recorded.
    let heard = ("anthropic", "heard");
    measure(other, heard, 0.4, now - 600_000, now + 3_600_000);
    measure(other, heard, 0.4, now - 500_000, elapsed);
    woken.push("usage.reset_due");
    until("due wake", || (lead.woken_by() == woken).then_some(()));
    measure(other, heard, 0.0, now - 50_000, elapsed + FIVE_HOURS);
    recorded(5);

    // One event for the row, whoever reports it, and only for the Coordinator.
    measure(busy, assumed, 0.96, now - 580_000, reset);
    measure(unknown, assumed, 0.97, now - 570_000, reset);
    woken.push("usage.threshold");
    until("row wake", || (lead.woken_by() == woken).then_some(()));
    // Two rows, so one event for each of them.
    let separate = ("anthropic", "");
    for (agent, at) in [(busy, 560_000), (unknown, 550_000)] {
        measure(agent, separate, 0.4, now - at, reset);
        measure(agent, separate, 0.96, now - at + 1_000, reset);
        woken.push("usage.threshold");
        until("separate wake", || (lead.woken_by() == woken).then_some(()));
    }
    let events = recorded(8);
    assert!(events[5].1.contains("unverified account"), "{events:?}");
    assert!(busy.wakes().is_empty());

    let shared = ("anthropic", "shared");
    for (agent, at) in [(busy, 500_000), (resting, 490_000), (unknown, 480_000)] {
        measure(agent, shared, 0.4, now - at, reset);
    }
    measure(busy, shared, 0.8, now - 400_000, reset);
    woken.push("usage.threshold");
    until("Coordinator wake", || {
        (lead.woken_by() == woken).then_some(())
    });
    assert!(busy.woken_by().is_empty());

    // Every agent on the account reports the same level.
    for (agent, at) in [(busy, 300_000), (resting, 290_000), (unknown, 280_000)] {
        measure(agent, shared, 0.96, now - at, reset);
    }
    woken.push("usage.threshold");
    until("agents and Coordinator", || {
        (lead.woken_by() == woken && busy.woken_by() == ["usage.threshold"]).then_some(())
    });

    // A new five-hour period starts early, with nothing used.
    measure(busy, shared, 0.0, now - 100_000, now - 100_000 + FIVE_HOURS);
    woken.push("usage.reset");
    until("reset wake", || (lead.woken_by() == woken).then_some(()));
    assert_eq!(busy.woken_by(), ["usage.threshold"]);
    for agent in [resting, unknown, other] {
        assert!(agent.wakes().is_empty());
    }
    let events = recorded(11);
    let kinds: Vec<_> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "usage.reset_due",
            "usage.threshold",
            "usage.reset",
            "usage.reset_due",
            "usage.reset",
            "usage.threshold",
            "usage.threshold",
            "usage.threshold",
            "usage.threshold",
            "usage.threshold",
            "usage.reset",
        ]
    );
    // An agent reads the same record, up to its page limit.
    assert_eq!(event_kinds(&other.history()).len(), 10);
    drop(_lifetime);
    daemon.shutdown_host();
}

/// One Usage Summary row without a verified account, used in two workspaces that each have
/// a Coordinator and a working agent.
#[test]
fn a_usage_row_wakes_the_coordinator_of_each_workspace_once() {
    let fixture = Fixture::new();
    let bin = fixture._root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut agents = Vec::new();
    let mut specs = Vec::new();
    for name in ["lead", "busy", "second-lead", "second-busy"] {
        let cwd = fixture.cwd.join(name);
        fs::create_dir(&cwd).unwrap();
        let (agent, spec) = Agent::new(&fixture, name, &fs::canonicalize(cwd).unwrap());
        agents.push(agent);
        specs.push(spec);
    }
    let mut daemon = start(&fixture, &bin);
    let [lead_spec, busy_spec, second_lead_spec, second_busy_spec] =
        <[PaneSpawnSpec; 4]>::try_from(specs).unwrap();
    let endpoint = daemon.open(bkpr_protocol::DEFAULT_SESSION_NAME, Some(lead_spec));
    let first = daemon.snapshot().workspaces.remove(0).id;
    open_window(&daemon, &first, &busy_spec);
    let mut second = String::new();
    for spec in [second_lead_spec, second_busy_spec] {
        if second.is_empty() {
            let created = daemon.send(Operation::WorkspaceCreate {
                name: Some("second".into()),
                initial: Some(spec),
            });
            second = created["workspace_id"].as_str().unwrap().to_owned();
            continue;
        }
        until("agent window", || {
            let mut workspaces = daemon.snapshot().workspaces.into_iter();
            let workspace = workspaces.find(|workspace| workspace.id == second).unwrap();
            let operation = Operation::WindowCreate {
                workspace_id: second.clone(),
                expected_revision: workspace.revision,
                name: None,
                spec: spec.clone(),
            };
            request(&daemon.socket, operation).unwrap().ok.then_some(())
        });
    }
    for agent in &agents {
        until("agent receiver", || agent.json("wakes.json"));
        agent.report("state=working");
    }
    let [lead, busy, second_lead, second_busy] = agents.as_slice() else {
        unreachable!()
    };
    until("agent statuses", || {
        let panes = daemon.snapshot().panes;
        let mut reported = panes.iter().map(|pane| pane.harness_status.is_some());
        reported.all(|reported| reported).then_some(())
    });
    let (_lifetime, authority) = register_channel_client(&endpoint);
    activate_channel_client(&endpoint, &authority);
    for (workspace_id, coordinator) in [(first, lead), (second, second_lead)] {
        let request = ChannelRequest::List {
            workspace_id,
            after: None,
            limit: 8,
        };
        let Some(Payload::Channels(ChannelResponse::Listed { channels, .. })) =
            request_channels(&endpoint.socket, &authority, request).result
        else {
            panic!("expected channel list");
        };
        let mut channels = channels.into_iter();
        let events = channels.find(|channel| channel.name == "#events").unwrap();
        appoint(
            &daemon,
            &endpoint.socket,
            &authority,
            events.id,
            coordinator,
        );
    }

    let now = unix_ms();
    let elapsed = now - 120_000;
    let row = ("opencode-go", "");
    let both = |expected: &[&str]| {
        until("both Coordinators", || {
            (lead.woken_by() == expected && second_lead.woken_by() == expected).then_some(())
        });
    };
    let measured = now - 500_000;
    measure(busy, row, 0.4, now - 600_000, now + 3_600_000);
    measure(second_busy, row, 0.4, now - 590_000, now + 3_600_000);
    measure(busy, row, 0.96, measured, now + 3_600_000);
    both(&["usage.threshold"]);
    // The other agent sees the same level, then the provider moves the reset to a time
    // that has already passed.
    measure(second_busy, row, 0.97, measured + 1, now + 3_600_000);
    measure(second_busy, row, 0.97, measured + 1, elapsed);
    both(&["usage.threshold", "usage.reset_due"]);
    // Both heard that it was due, so this is only recorded. The next level wakes them again,
    // which shows that no wake for the confirmation is still on its way.
    measure(busy, row, 0.0, now - 50_000, elapsed + FIVE_HOURS);
    measure(second_busy, row, 0.1, now - 40_000, elapsed + FIVE_HOURS);
    measure(second_busy, row, 0.6, now - 30_000, elapsed + FIVE_HOURS);
    let woken = ["usage.threshold", "usage.reset_due", "usage.threshold"];
    both(&woken);
    for agent in [busy, second_busy] {
        assert!(agent.wakes().is_empty());
        let mut kinds = event_kinds(&agent.history());
        kinds.sort();
        let recorded = [
            "usage.reset",
            "usage.reset_due",
            "usage.threshold",
            "usage.threshold",
        ];
        assert_eq!(kinds, recorded);
    }
    drop(_lifetime);
    daemon.shutdown_host();
}
