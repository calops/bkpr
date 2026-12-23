//! Forge transitions reach only the managed agents working on them, through a real
//! daemon, an owned `gh` stand-in and authenticated agent processes.
use super::*;
use bkpr_protocol::{
    AgentReceiverMode, AgentRequest, AgentWakeOutcome, Payload,
    channels::{ChannelId, ChannelRequest, ChannelResponse, ParticipantKind},
};
use serde_json::{Value, json};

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
    loop {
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
        wakes.push(agent(AgentRequest::ChannelWake {
            batch_id: id.clone(),
            max_body_bytes: Some(4096),
            include_source: false,
        }));
        agent(AgentRequest::WakeOutcome {
            receiver_id: receiver.clone(),
            notification_id: id,
            generation: notification["generation"].as_u64().unwrap(),
            outcome: AgentWakeOutcome::Unknown {
                reason: "fixture".into(),
            },
        });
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
        "object":{"target":{"oid":"published","statusCheckRollup":{"contexts":{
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

    let mut command = fixture.host_command();
    let path = std::env::var_os("PATH").unwrap();
    command.env(
        "PATH",
        std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&path)))
            .unwrap(),
    );
    let mut daemon = Daemon {
        child: command.spawn().unwrap(),
        socket: fixture.socket.clone(),
        host_socket: fixture.host_socket(),
    };
    until("host daemon", || {
        request(&daemon.host_socket, Operation::DaemonInfo)
            .is_ok_and(|response| response.ok)
            .then_some(())
    });
    let endpoint = daemon.open(bkpr_protocol::DEFAULT_SESSION_NAME, Some(author_spec));
    let workspace = daemon.snapshot().workspaces.remove(0).id;
    for spec in [sibling_spec, unrelated_spec, stranger_spec] {
        // Live metadata may advance the revision between the snapshot and the request.
        until("agent window", || {
            let expected_revision = daemon.snapshot().workspaces.remove(0).revision;
            let created = request(
                &daemon.socket,
                Operation::WindowCreate {
                    workspace_id: workspace.clone(),
                    expected_revision,
                    name: None,
                    spec: spec.clone(),
                },
            )
            .unwrap();
            created.ok.then_some(())
        });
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
    until("job failure wakes", || {
        (author.wakes().len() == 1 && sibling.wakes().len() == 1).then_some(())
    });
    refresh(&daemon, &elsewhere);
    until("second workspace wake", || {
        (elsewhere.wakes().len() == 1).then_some(())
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
    until("job success wakes", || {
        (author.wakes().len() == 2 && sibling.wakes().len() == 2).then_some(())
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
    until("merge wakes", || {
        (author.wakes().len() == 3 && sibling.wakes().len() == 3).then_some(())
    });
    refresh(&daemon, &unrelated);

    // Every member can read the record, including agents it did not wake.
    let kinds = event_kinds(&stranger.history());
    assert_eq!(kinds.len(), 3, "{kinds:?}");
    assert!(kinds.contains(&"ci.job_failed".into()));
    assert!(kinds.contains(&"ci.job_passed".into()));
    assert!(kinds.contains(&"pull_request.merged".into()));
    assert_eq!(event_kinds(&elsewhere.history()), ["ci.job_failed"]);
    unrelated.history();
    assert!(unrelated.wakes().is_empty(), "{:?}", unrelated.wakes());
    assert!(stranger.wakes().is_empty(), "{:?}", stranger.wakes());
    assert_eq!(elsewhere.wakes().len(), 1);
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
    let mut transcript = String::new();
    for workspace_id in [workspace, second] {
        let ChannelResponse::Listed {
            channels: listed, ..
        } = channels(ChannelRequest::List {
            workspace_id: workspace_id.clone(),
            after: None,
            limit: 8,
        })
        else {
            panic!("expected channel list");
        };
        assert!(listed.iter().all(|channel| !channel.unread_attention));
        let channel = listed
            .iter()
            .find(|channel| channel.name == "#events")
            .unwrap();
        let ChannelRequest::History {
            before,
            after,
            limit,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
            ..
        } = events_history()
        else {
            unreachable!()
        };
        let ChannelResponse::History { mut messages, .. } = channels(ChannelRequest::History {
            channel_id: channel.id.clone(),
            before,
            after,
            limit,
            supports_file_attachments,
            supports_attachment_spans,
            supports_events,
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
