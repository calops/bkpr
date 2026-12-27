use bkpr_protocol::usage::UsageThresholds;
#[cfg(feature = "foreground")]
use slint::ModelExt;
use slint::{ComponentHandle as _, Model, ModelRc, SharedString, VecModel};
use std::net::{Ipv4Addr, Ipv6Addr};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

slint::include_modules!();
mod chat_markdown;
pub use bkpr_mobile_core::links::external_link_url;
pub use chat_markdown::{
    AttachmentCaption, Styled, chat_blocks, chat_markdown, chat_markdown_with_attachments,
};
mod usage;
pub use usage::{UsageProjection, usage_projection};
mod recording;
#[cfg(feature = "foreground")]
pub use recording::Scene as PaneProjection;

#[cfg(feature = "foreground")]
fn tracked_remote_connections(
    connections: &ModelRc<RemoteConnection>,
) -> impl Iterator<Item = RemoteConnection> + '_ {
    connections.model_tracker().track_row_count_changes();
    (0..connections.row_count()).filter_map(|row| connections.row_data_tracked(row))
}

/// Bind the foreground catalog's remote lookups, connection notice and empty-state projection.
#[cfg(feature = "foreground")]
pub fn bind_foreground_catalog(view: &ForegroundPane) {
    view.on_connected_index(|hosts, id| {
        hosts
            .iter()
            .position(|host| host.id == id)
            .map_or(-1, |index| index as i32)
    });
    view.on_remote_connection(|connections, id| {
        tracked_remote_connections(&connections)
            .find(|remote| remote.id == id)
            .unwrap_or_default()
    });
    view.on_remote_notice(|connections| {
        let mut waiting = false;
        let mut retrying = false;
        for remote in tracked_remote_connections(&connections).filter(|remote| remote.enabled) {
            match remote.status {
                RemoteConnectionStatus::Error => {
                    return "A remote couldn’t connect. Open Manage sessions to retry.".into();
                }
                RemoteConnectionStatus::Retrying => retrying = true,
                RemoteConnectionStatus::Connecting | RemoteConnectionStatus::Off => waiting = true,
                RemoteConnectionStatus::Connected => {}
            }
        }
        if retrying {
            "Reconnecting to a saved remote…".into()
        } else if waiting {
            "Waiting for a saved remote to connect…".into()
        } else {
            SharedString::default()
        }
    });
    view.on_has_shown_sessions(|hosts| {
        hosts.model_tracker().track_row_count_changes();
        hosts.iter().any(|host| {
            host.shown.model_tracker().track_row_count_changes();
            host.shown.row_count() != 0
        })
    });
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_namespace = ["window", "bkprPreviewBridge"])]
extern "C" {
    #[wasm_bindgen(js_name = isComparison)]
    fn is_comparison() -> bool;
    #[wasm_bindgen(js_name = replayReference)]
    fn replay_reference() -> bool;
    #[wasm_bindgen(js_name = replayReady)]
    fn replay_ready(show: JsValue, last: i32, stats: JsValue, open: JsValue);
    #[wasm_bindgen(js_name = replaySelected)]
    fn replay_selected(index: i32);

    fn navigated(workspace: i32, pane: i32, remote: &str);

    fn created(workspace: i32, pane: i32, harness: i32);

    fn workspace_created(session: i32, workspace: i32, name: &str);

    fn posted(workspace: i32, channel: i32, row: i32, text: &str);

    fn attachment_changed(session: i32, attached: bool);

    fn configured(previous: &str, address: &str, user: &str, port: &str);

    fn connection_changed(id: &str, connected: bool);

    fn remote_removed(id: &str);

    fn ready(
        show_view: JsValue,
        add_sample: JsValue,
        add_message: JsValue,
        set_attachment: JsValue,
        save_remote: JsValue,
        set_remote_connection: JsValue,
        remove_remote: JsValue,
        add_workspace: JsValue,
    );
}

const CHANNEL_NAMES: [&str; 8] = [
    "#desk",
    "#team",
    "#coordinator",
    "#design",
    "#review",
    "#build",
    "#release",
    "#handoff",
];
const CHANNELS: i32 = CHANNEL_NAMES.len() as i32;
const INITIAL_HOSTS: [&str; 2] = ["devbox", "buildbox"];
const EXTRA_HOSTS: [(&str, [(&str, &str); 2]); 6] = [
    (
        "arm-forge",
        [("ARM runners", "runner"), ("Kernel experiments", "kernels")],
    ),
    (
        "studio",
        [("Design bench", "preview-kit"), ("Asset library", "assets")],
    ),
    (
        "edge-gateway",
        [
            ("Edge services", "edge-agent"),
            ("Failover drill", "failover"),
        ],
    ),
    (
        "docs-node",
        [("Docs publishing", "handbook"), ("Translations", "locales")],
    ),
    (
        "staging-east",
        [("Integration", "stage-api"), ("Data refresh", "fixtures")],
    ),
    (
        "vault-box",
        [
            ("Archive", "archive"),
            ("Restore rehearsal", "backup-check"),
        ],
    ),
];
const WORKSPACE_LANES: [(&str, &str, &str); 7] = [
    ("integration", "test", "Integration checks"),
    ("startup", "perf", "Startup profiling"),
    ("traces", "feat", "Trace review"),
    ("migration", "feat", "Migration rehearsal"),
    ("cleanup", "chore", "Maintenance sweep"),
    ("compat", "fix", "Compatibility review"),
    ("handoff", "docs", "Owner handoff"),
];

const DESK_EXCHANGES: [(&str, &str); 10] = [
    (
        "Where should I start?",
        "The worktree already has the notes. Start with the short reproduction before changing anything.",
    ),
    (
        "Is the baseline still clean?",
        "Yes. I saved the baseline output separately so we can compare it with the next run.",
    ),
    (
        "Try the narrow case first.",
        "That was enough to reproduce the difference. Nothing outside this checkout was touched.",
    ),
    (
        "Does it happen on a clean restart?",
        "Only on the first attempt. The second pass is steady.",
    ),
    (
        "What changed between those runs?",
        "The opening sequence took a different path. The rest of the output lines up.",
    ),
    (
        "Can we isolate that in a smaller check?",
        "I have a two-step reproduction with the same result and less setup.",
    ),
    (
        "Keep the old result around.",
        "Both versions are in the scratch notes, marked before and after.",
    ),
    (
        "Anything surprising in the rest of the log?",
        "One warning was from the fixture, not the change. I recorded why it can be ignored here.",
    ),
    (
        "Check the recovery path too.",
        "It returns to the expected state without leaving anything running.",
    ),
    (
        "Leave me a short review note.",
        "The recap is ready. It links the exact check instead of the full transcript.",
    ),
];

const TEAM_EXCHANGES: [(&str, &str); 10] = [
    (
        "Who has this one?",
        "I can take the first pass. Leave the branch available until the handoff.",
    ),
    (
        "Do you need a second host?",
        "Not yet. I’ll ask for one once the local baseline is recorded.",
    ),
    (
        "Please keep the notes together.",
        "I moved the scratch details into the shared recap and left a link from the handoff.",
    ),
    (
        "Any conflict with today’s release work?",
        "No. This is separate from the release branch.",
    ),
    (
        "Can review start in parallel?",
        "Yes. The notes distinguish the ready part from the environment check still in progress.",
    ),
    (
        "I’ve reserved a short review window.",
        "Thanks. I’ll post the result before then and flag anything that needs a live look.",
    ),
    (
        "Should we keep both comparisons?",
        "Keep the shorter one in the recap. The full log can stay with the fixture.",
    ),
    (
        "What should the next person verify?",
        "Start with the listed revision and the single narrow case; the extra runs are optional.",
    ),
    (
        "Is there anything to coordinate before sign-off?",
        "Just check that the handoff names the owner and that the notes are readable off the host.",
    ),
    (
        "I’ll leave this thread open for questions.",
        "Good. Decisions go here; raw output can stay in the desk thread.",
    ),
];
const SAMPLE_USER: &str = "demo";
const SAMPLE_PORT: u16 = 22;

fn empty_lists<T: Clone + 'static>(count: usize) -> ModelRc<ModelRc<T>> {
    ModelRc::new(
        (0..count)
            .map(|_| ModelRc::new(VecModel::<T>::default()))
            .collect::<VecModel<_>>(),
    )
}

fn thread_row(workspace: i32, channel: i32) -> Option<usize> {
    if !(0..CHANNELS).contains(&channel) {
        return None;
    }
    usize::try_from(workspace.checked_mul(CHANNELS)?.checked_add(channel)?).ok()
}

fn append_row<T>(
    model: &ModelRc<T>,
    offset: usize,
    expected: Option<i32>,
    value: impl FnOnce(usize) -> T,
) -> Option<i32> {
    let row = model.row_count();
    let index = i32::try_from(offset + row).ok()?;
    // Both live mirrors and replays carry the original index. An app only
    // accepts the next row, so a replay cannot append a row it already has.
    if expected.is_some_and(|expected| expected != index) {
        return None;
    }
    model.insert_row(row, value(row)).ok()?;
    Some(index)
}

fn append_sample(
    app: &AppWindow,
    workspace: i32,
    harness: Harness,
    expected: Option<i32>,
) -> Option<i32> {
    let workspace = usize::try_from(workspace).ok()?;
    let seed = app.get_workspaces().row_data(workspace)?.panes;
    let primary = seed.row_data(0)?;
    let added = app.get_added_panes().row_data(workspace)?;
    let name = match harness {
        Harness::Codex => "Codex",
        Harness::Claude => "Claude",
        Harness::Shell => "Shell",
        _ => return None,
    };
    append_row(&added, seed.row_count(), expected, |row| PaneFixture {
        title: slint::format!("{name} sample {}", row + 1),
        harness,
        status: PaneState::Idle,
        ..primary
    })
}

fn append_message(
    app: &AppWindow,
    thread: usize,
    text: impl AsRef<str> + Into<SharedString>,
    expected: Option<i32>,
) -> Option<i32> {
    if text.as_ref().trim().is_empty() {
        return None;
    }
    let messages = app.get_posted_messages().row_data(thread)?;
    append_row(&messages, 0, expected, |_| text.into())
}

fn rows<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn push_row<T>(model: &ModelRc<T>, value: T) {
    model
        .insert_row(model.row_count(), value)
        .expect("preview model supports insertion");
}

fn append_workspace(
    app: &AppWindow,
    session: i32,
    name: &str,
    expected: Option<i32>,
) -> Result<i32, &'static str> {
    let session_index = usize::try_from(session).map_err(|_| "Session not found.")?;
    let members = app
        .get_members()
        .row_data(session_index)
        .ok_or("Session not found.")?;
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a workspace name.");
    }
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("Use up to 64 characters, without control characters.");
    }
    let workspaces = app.get_workspaces();
    if members.iter().any(|index| {
        workspaces
            .row_data(index as usize)
            .is_some_and(|workspace| workspace.name.as_str() == name)
    }) {
        return Err("This session already has a workspace with that name.");
    }
    let pane = members
        .row_data(0)
        .and_then(|index| workspaces.row_data(index as usize))
        .and_then(|workspace| workspace.panes.row_data(0))
        .expect("every fixture session has an initial pane");
    let workspace = append_row(&workspaces, 0, expected, |_| WorkspaceFixture {
        name: name.into(),
        session,
        projects: rows(vec![pane.project.clone()]),
        panes: rows(vec![PaneFixture {
            title: "Workspace shell".into(),
            harness: Harness::Shell,
            status: PaneState::Idle,
            ..pane
        }]),
        desk: rows(vec![SamplePost {
            author: "You".into(),
            body: slint::format!("Notes for {name} start here."),
            own: true,
            attachments: ModelRc::default(),
        }]),
        team: rows(vec![SamplePost {
            author: "You".into(),
            body: slint::format!("Use this thread to coordinate work in {name}."),
            own: true,
            attachments: ModelRc::default(),
        }]),
        ..WorkspaceFixture::default()
    })
    .ok_or("Unable to add this workspace.")?;
    push_row(&app.get_states(), PaneState::Idle);
    push_row(&app.get_added_panes(), ModelRc::default());
    let messages = app.get_posted_messages();
    let drafts = app.get_drafts();
    for _ in 0..CHANNELS {
        push_row(&messages, ModelRc::default());
        push_row(&drafts, SharedString::default());
    }
    let attachments = app.get_draft_attachments();
    for _ in 0..CHANNELS {
        push_row(&attachments, SharedString::default());
    }
    // Publish membership after all workspace-indexed models are ready.
    push_row(&members, workspace);
    Ok(workspace)
}

fn add_fixture_workspaces(
    workspaces: &mut Vec<WorkspaceFixture>,
    session: usize,
    scope: &str,
    project: &ProjectFixture,
    seeded: usize,
) {
    for (lane, &(topic, branch_prefix, title)) in WORKSPACE_LANES.iter().enumerate().skip(seeded) {
        let name = slint::format!("{scope}-{topic}");
        let title: SharedString = title.into();
        let status = if session == 0 || !session.is_multiple_of(5) {
            match (session + lane) % 7 {
                0 | 5 => PaneState::Waiting,
                1..=3 => PaneState::Running,
                _ => PaneState::Idle,
            }
        } else {
            PaneState::Idle
        };
        let (unread, notification) = match status {
            PaneState::Waiting => (2, slint::format!("{title} needs review.")),
            PaneState::Running if lane % 3 == 0 => {
                (1, slint::format!("{title}: first check passed."))
            }
            _ => (0, SharedString::default()),
        };
        let directory = slint::format!("~/worktrees/{name}");
        let mut panes = vec![PaneFixture {
            title,
            project: project.clone(),
            harness: [Harness::Codex, Harness::Claude][(session + lane) % 2],
            status,
            branch: slint::format!("{branch_prefix}/{name}"),
            directory: directory.clone(),
        }];
        if lane % 3 != 1 {
            panes.push(PaneFixture {
                title: slint::format!("{scope} shell"),
                project: project.clone(),
                harness: Harness::Shell,
                status: PaneState::Idle,
                branch: panes[0].branch.clone(),
                directory,
            });
        }
        let mut projects = vec![project.clone()];
        if lane == 6 {
            let runbooks = ProjectFixture {
                name: "runbooks".into(),
                accent: ProjectAccent::Green,
            };
            panes.push(PaneFixture {
                title: "Runbook update".into(),
                project: runbooks.clone(),
                harness: Harness::Claude,
                status: PaneState::Idle,
                branch: slint::format!("docs/{scope}-handoff"),
                directory: "~/docs/runbooks".into(),
            });
            projects.push(runbooks);
        }
        workspaces.push(WorkspaceFixture {
            name,
            session: session as i32,
            unread,
            notification,
            projects: rows(projects),
            panes: rows(panes),
            ..WorkspaceFixture::default()
        });
    }
}

fn add_fixture_session(
    sessions: &mut Vec<SessionFixture>,
    workspaces: &mut Vec<WorkspaceFixture>,
    host: &str,
    name: &str,
    project_name: &str,
    initially_attached: bool,
) {
    let session = sessions.len();
    sessions.push(SessionFixture {
        name: name.into(),
        host: host.into(),
        initially_attached,
    });
    let project = ProjectFixture {
        name: project_name.into(),
        accent: [
            ProjectAccent::Blue,
            ProjectAccent::Violet,
            ProjectAccent::Green,
        ][session % 3],
    };
    add_fixture_workspaces(workspaces, session, project_name, &project, 0);
}

fn fixture_history(
    author: &SharedString,
    opening: SharedString,
    exchanges: &[(SharedString, SharedString)],
    recent: &ModelRc<SamplePost>,
    latest: impl FnOnce() -> SharedString,
) -> ModelRc<SamplePost> {
    let you = SharedString::from("You");
    let mut posts = Vec::with_capacity(1 + 2 * exchanges.len() + recent.row_count().max(1));
    posts.push(SamplePost {
        author: you.clone(),
        body: opening,
        own: true,
        attachments: ModelRc::default(),
    });
    for (question, answer) in exchanges {
        posts.push(SamplePost {
            author: you.clone(),
            body: question.clone(),
            own: true,
            attachments: ModelRc::default(),
        });
        posts.push(SamplePost {
            author: author.clone(),
            body: answer.clone(),
            own: false,
            attachments: ModelRc::default(),
        });
    }
    if recent.row_count() == 0 {
        posts.push(SamplePost {
            author: author.clone(),
            body: latest(),
            own: false,
            attachments: ModelRc::default(),
        });
    } else {
        posts.extend(recent.iter());
    }
    rows(posts)
}

fn install_fixtures(app: &AppWindow, thresholds: &UsageThresholds) {
    let mut sessions: Vec<_> = app.get_sessions().iter().collect();
    let mut workspaces: Vec<_> = app.get_workspaces().iter().collect();
    // Keep the Slint seed rows at their existing indices for comparison navigation.
    let seed_count = workspaces.len();
    for (session, scope) in ["mux", "pkg", "review", "lab"].into_iter().enumerate() {
        let mut owned = workspaces[..seed_count]
            .iter()
            .filter(|workspace| workspace.session == session as i32);
        let project = owned
            .next()
            .and_then(|workspace| workspace.projects.row_data(0))
            .expect("each seeded session has a primary project");
        let seeded = 1 + owned.count();
        add_fixture_workspaces(&mut workspaces, session, scope, &project, seeded);
    }
    add_fixture_session(
        &mut sessions,
        &mut workspaces,
        "buildbox",
        "Delivery",
        "publisher",
        true,
    );
    for (host, seats) in EXTRA_HOSTS {
        for (seat, (name, project)) in seats.into_iter().enumerate() {
            add_fixture_session(
                &mut sessions,
                &mut workspaces,
                host,
                name,
                project,
                seat == 0,
            );
        }
    }

    let shared_exchange = |(question, answer): (&str, &str)| (question.into(), answer.into());
    let desk = DESK_EXCHANGES.map(shared_exchange);
    let team = TEAM_EXCHANGES.map(shared_exchange);
    let coordinators = ["Nora", "Mika", "Jules"].map(SharedString::from);
    for workspace in &mut workspaces {
        let pane = workspace.panes.row_data(0).expect("a seeded pane");
        let name = &workspace.name;
        workspace.desk = fixture_history(
            &pane.title,
            slint::format!("Let’s use this desk for {name}."),
            &desk,
            &workspace.desk,
            || match pane.status {
                PaneState::Waiting => slint::format!("{name} is ready for your review."),
                PaneState::Running => slint::format!("Checks are running on {}.", pane.branch),
                PaneState::Idle => slint::format!("{name} is parked. The worktree is clean."),
                _ => SharedString::default(),
            },
        );
        workspace.team = fixture_history(
            &coordinators[workspace.session as usize % coordinators.len()],
            slint::format!("Use this thread for the {name} handoff."),
            &team,
            &workspace.team,
            || slint::format!("The handoff for {name} is in the workspace notes."),
        );
    }
    app.set_sessions(rows(sessions));
    usage::bind_fixture_usage(app, thresholds);
    app.set_workspaces(rows(workspaces));
}

fn install_session_summary(app: &AppWindow) {
    let count = app.get_sessions().row_count();
    let workspaces = app.get_workspaces();
    let mut members = vec![Vec::new(); count];
    let mut waiting = vec![0; count];
    let mut unread = vec![0; count];
    let mut states = Vec::with_capacity(workspaces.row_count());
    for (index, workspace) in workspaces.iter().enumerate() {
        let session = workspace.session as usize;
        members[session].push(index as i32);
        unread[session] += workspace.unread;
        let mut state = PaneState::Idle;
        for pane in workspace.panes.iter() {
            match pane.status {
                PaneState::Waiting => {
                    state = PaneState::Waiting;
                    break;
                }
                PaneState::Running => state = PaneState::Running,
                _ => {}
            }
        }
        waiting[session] += i32::from(state == PaneState::Waiting);
        states.push(state);
    }
    app.set_members(rows(members.into_iter().map(rows).collect()));
    app.set_states(rows(states));
    app.set_waiting(rows(waiting));
    app.set_unread(rows(unread));
}

fn install_hosts(app: &AppWindow) {
    let flags: Vec<_> = app
        .get_sessions()
        .iter()
        .map(|session| session.initially_attached)
        .collect();
    app.set_attached(rows(
        flags
            .iter()
            .enumerate()
            .filter_map(|(index, &attached)| attached.then_some(index as i32))
            .collect(),
    ));
    app.set_attachment_flags(rows(flags));

    app.set_hosts(rows(
        INITIAL_HOSTS
            .into_iter()
            .chain(EXTRA_HOSTS.map(|(host, _)| host))
            .map(|address| PreviewRemote {
                id: slint::format!("{SAMPLE_USER}@{address}:{SAMPLE_PORT}"),
                host: RemoteHost {
                    address: address.into(),
                    user: SAMPLE_USER.into(),
                    port: i32::from(SAMPLE_PORT),
                },
                connected: true,
                sessions: sample_sessions(app, address),
            })
            .collect(),
    ));
}

fn sample_sessions(app: &AppWindow, address: &str) -> ModelRc<i32> {
    rows(
        app.get_sessions()
            .iter()
            .enumerate()
            .filter_map(|(index, session)| (session.host == address).then_some(index as i32))
            .collect(),
    )
}

fn remote_row(hosts: &ModelRc<PreviewRemote>, id: &str) -> Option<(usize, PreviewRemote)> {
    hosts.iter().enumerate().find(|(_, remote)| remote.id == id)
}

fn host_address(address: &str) -> Option<SharedString> {
    if address.contains(':') {
        let literal = address
            .strip_prefix('[')
            .and_then(|address| address.strip_suffix(']'))
            .unwrap_or(address);
        return literal
            .parse::<Ipv6Addr>()
            .ok()
            .map(|ip| slint::format!("{ip}"));
    }
    let name = address.strip_suffix('.').unwrap_or(address);
    if name.len() > 253
        || !name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    if name.contains('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        name.parse::<Ipv4Addr>().ok()?;
    }
    Some(if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        name.to_ascii_lowercase().into()
    } else {
        name.into()
    })
}

fn save_remote(
    app: &AppWindow,
    previous: &str,
    address: &str,
    user: &SharedString,
    port: &str,
) -> Result<bool, &'static str> {
    let address = host_address(address)
        .ok_or("Enter a hostname or IP address, without a URL, user or port.")?;
    if user.is_empty() || user.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Enter an SSH user without spaces.");
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|&value| value != 0 && port.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or("Enter a port between 1 and 65535.")?;

    let hosts = app.get_hosts();
    let existing = if previous.is_empty() {
        None
    } else {
        Some(remote_row(&hosts, previous).ok_or("This remote was removed.")?)
    };
    let id = slint::format!("{user}@{address}:{port}");
    if id == previous {
        return Ok(false);
    }
    if remote_row(&hosts, &id).is_some() {
        return Err("This host is already configured.");
    }

    let sessions = if user.as_str() == SAMPLE_USER && port == SAMPLE_PORT {
        sample_sessions(app, &address)
    } else {
        ModelRc::default()
    };
    let next = PreviewRemote {
        id,
        host: RemoteHost {
            address,
            user: user.clone(),
            port: i32::from(port),
        },
        connected: false,
        sessions,
    };
    if let Some((index, remote)) = existing {
        clear_remote_attachment(app, &remote);
        hosts.set_row_data(index, next);
    } else {
        hosts
            .insert_row(hosts.row_count(), next)
            .expect("configured host model supports insertion");
    }
    Ok(true)
}

fn clear_remote_attachment(app: &AppWindow, remote: &PreviewRemote) {
    let flags = app.get_attachment_flags();
    let attached = app.get_attached();
    for session in remote.sessions.iter() {
        if flags.row_data(session as usize) != Some(true) {
            continue;
        }
        if remote.connected {
            set_attachment_visibility(&attached, session, false);
        }
        flags.set_row_data(session as usize, false);
    }
}

fn set_remote_connection(app: &AppWindow, id: &str, desired: bool) -> bool {
    let hosts = app.get_hosts();
    let Some((index, mut remote)) = remote_row(&hosts, id) else {
        return false;
    };
    if remote.connected == desired {
        return false;
    }
    let flags = app.get_attachment_flags();
    let attached = app.get_attached();
    for session in remote.sessions.iter() {
        if flags.row_data(session as usize) == Some(true) {
            set_attachment_visibility(&attached, session, desired);
        }
    }
    remote.connected = desired;
    hosts.set_row_data(index, remote);
    true
}

fn remove_remote(app: &AppWindow, id: &str) -> bool {
    let hosts = app.get_hosts();
    let Some((index, remote)) = remote_row(&hosts, id) else {
        return false;
    };
    clear_remote_attachment(app, &remote);
    hosts
        .remove_row(index)
        .expect("configured host model supports removal");
    true
}

fn set_session_attachment(app: &AppWindow, session: i32, desired: bool) -> Option<bool> {
    let index = usize::try_from(session).ok()?;
    if !app
        .get_hosts()
        .iter()
        .any(|remote| remote.connected && remote.sessions.iter().any(|id| id == session))
    {
        return None;
    }
    let flags = app.get_attachment_flags();
    let current = flags.row_data(index)?;
    if current == desired {
        return Some(false);
    }

    set_attachment_visibility(&app.get_attached(), session, desired);
    flags.set_row_data(index, desired);
    Some(true)
}

fn set_attachment_visibility(attached: &ModelRc<i32>, session: i32, visible: bool) {
    if visible {
        attached
            .insert_row(attached.row_count(), session)
            .expect("attached session model supports insertion");
    } else {
        let row = attached
            .iter()
            .position(|id| id == session)
            .expect("attached session has a row");
        attached
            .remove_row(row)
            .expect("attached session model supports removal");
    }
}

fn install_local_actions(app: &AppWindow, _comparison: bool) {
    install_hosts(app);

    let weak = app.as_weak();
    app.on_save_remote(move |previous, address, user, port| {
        let Some(app) = weak.upgrade() else {
            return "Preview unavailable.".into();
        };
        match save_remote(&app, &previous, &address, &user, &port) {
            Ok(_changed) => {
                #[cfg(target_arch = "wasm32")]
                if _changed && _comparison {
                    configured(&previous, &address, &user, &port);
                }
                SharedString::default()
            }
            Err(error) => error.into(),
        }
    });

    let weak = app.as_weak();
    app.on_set_remote_connection(move |id, connected| {
        if let Some(app) = weak.upgrade() {
            let _changed = set_remote_connection(&app, &id, connected);
            #[cfg(target_arch = "wasm32")]
            if _changed && _comparison {
                connection_changed(&id, connected);
            }
        }
    });

    let weak = app.as_weak();
    app.on_remove_remote(move |id| {
        let Some(app) = weak.upgrade() else {
            return false;
        };
        let changed = remove_remote(&app, &id);
        #[cfg(target_arch = "wasm32")]
        if changed && _comparison {
            remote_removed(&id);
        }
        changed
    });

    let weak = app.as_weak();
    app.on_set_attachment(move |session, desired| {
        let Some(_changed) = weak
            .upgrade()
            .and_then(|app| set_session_attachment(&app, session, desired))
        else {
            return false;
        };
        #[cfg(target_arch = "wasm32")]
        if _changed && _comparison {
            attachment_changed(session, desired);
        }
        true
    });

    let workspaces = app.get_workspaces().row_count();
    app.set_channels(rows(
        CHANNEL_NAMES
            .map(|name| ChannelChoice {
                id: name.into(),
                label: name.into(),
            })
            .to_vec(),
    ));
    let threads = workspaces * CHANNELS as usize;
    app.set_added_panes(empty_lists(workspaces));
    app.set_posted_messages(empty_lists(threads));
    app.set_drafts(ModelRc::new(VecModel::from(vec![
        SharedString::default();
        threads
    ])));
    app.set_draft_attachments(ModelRc::new(VecModel::from(vec![
        SharedString::default();
        threads
    ])));

    let weak = app.as_weak();
    app.on_create_workspace(move |session, name| {
        let Some(app) = weak.upgrade() else {
            return "Preview unavailable.".into();
        };
        match append_workspace(&app, session, &name, None) {
            Ok(_workspace) => {
                #[cfg(target_arch = "wasm32")]
                if _comparison {
                    workspace_created(session, _workspace, name.trim());
                }
                SharedString::default()
            }
            Err(error) => error.into(),
        }
    });

    let weak = app.as_weak();
    app.on_create_sample(move |workspace, harness| {
        let Some(pane) = weak
            .upgrade()
            .and_then(|app| append_sample(&app, workspace, harness, None))
        else {
            return -1;
        };
        #[cfg(target_arch = "wasm32")]
        if _comparison {
            created(workspace, pane, harness as i32);
        }
        pane
    });

    let weak = app.as_weak();
    app.on_edit_draft(move |workspace, channel, text| {
        if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
            let drafts = app.get_drafts();
            if thread < drafts.row_count() {
                drafts.set_row_data(thread, text);
            }
        }
    });

    let weak = app.as_weak();
    app.on_post_sample(move |workspace, channel, text| {
        let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) else {
            return false;
        };
        #[cfg(target_arch = "wasm32")]
        let outbound = _comparison.then(|| text.clone());
        let Some(_row) = append_message(&app, thread, text, None) else {
            return false;
        };
        app.get_drafts()
            .set_row_data(thread, SharedString::default());
        app.get_draft_attachments()
            .set_row_data(thread, SharedString::default());
        #[cfg(target_arch = "wasm32")]
        if let Some(text) = outbound {
            posted(workspace, channel, _row, &text);
        }
        true
    });

    let weak = app.as_weak();
    app.on_attach_sample(move |workspace, channel| {
        if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
            let attachments = app.get_draft_attachments();
            if thread < attachments.row_count() {
                let current = attachments.row_data(thread).unwrap_or_default();
                let next = match current.as_str() {
                    "" => "design-notes.txt",
                    "design-notes.txt" => "design-notes.txt|layout-preview.png",
                    "layout-preview.png" => "design-notes.txt|layout-preview.png",
                    _ => "design-notes.txt",
                };
                attachments.set_row_data(thread, next.into());
            }
        }
    });

    let weak = app.as_weak();
    app.on_clear_attachment(move |workspace, channel, key| {
        if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
            let attachments = app.get_draft_attachments();
            if thread < attachments.row_count() {
                let current = attachments.row_data(thread).unwrap_or_default();
                let remaining = if key.is_empty() {
                    String::new()
                } else {
                    current
                        .split('|')
                        .filter(|name| *name != key.as_str())
                        .collect::<Vec<_>>()
                        .join("|")
                };
                attachments.set_row_data(thread, remaining.into());
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn connect_comparison(app: &AppWindow) {
    app.on_replay_selected(replay_selected);
    app.on_navigated(|workspace, pane, remote| navigated(workspace, pane, &remote));
    let weak = app.as_weak();
    let show_view =
        Closure::<dyn Fn(i32, i32, String)>::own_aborting(move |workspace, pane, id: String| {
            if let Some(app) = weak.upgrade() {
                app.set_editing_remote(
                    remote_row(&app.get_hosts(), &id)
                        .map(|(_, remote)| remote)
                        .unwrap_or_default(),
                );
                app.invoke_show_view(workspace, pane);
            }
        });
    let weak = app.as_weak();
    let add_sample = Closure::<dyn Fn(i32, i32, i32)>::own_aborting(move |workspace, pane, id| {
        let harness = [Harness::Codex, Harness::Claude, Harness::Shell]
            .into_iter()
            .find(|harness| *harness as i32 == id);
        if let Some((app, harness)) = weak.upgrade().zip(harness) {
            append_sample(&app, workspace, harness, Some(pane));
        }
    });
    let weak = app.as_weak();
    let add_message = Closure::<dyn Fn(i32, i32, i32, String)>::own_aborting(
        move |workspace, channel, row, text| {
            if let Some((app, thread)) = weak.upgrade().zip(thread_row(workspace, channel)) {
                append_message(&app, thread, text, Some(row));
            }
        },
    );
    let weak = app.as_weak();
    let set_attachment = Closure::<dyn Fn(i32, bool)>::own_aborting(move |session, desired| {
        if let Some(app) = weak.upgrade() {
            set_session_attachment(&app, session, desired);
        }
    });
    let weak = app.as_weak();
    let save_remote = Closure::<dyn Fn(String, String, String, String)>::own_aborting(
        move |previous: String, address: String, user: String, port: String| {
            if let Some(app) = weak.upgrade() {
                let _ = save_remote(&app, &previous, &address, &user.into(), &port);
            }
        },
    );
    let weak = app.as_weak();
    let set_remote_connection =
        Closure::<dyn Fn(String, bool)>::own_aborting(move |id: String, connected| {
            if let Some(app) = weak.upgrade() {
                set_remote_connection(&app, &id, connected);
            }
        });
    let weak = app.as_weak();
    let remove_remote = Closure::<dyn Fn(String)>::own_aborting(move |id: String| {
        if let Some(app) = weak.upgrade() {
            remove_remote(&app, &id);
        }
    });
    let weak = app.as_weak();
    let add_workspace = Closure::<dyn Fn(i32, i32, String)>::own_aborting(
        move |session, workspace, name: String| {
            if let Some(app) = weak.upgrade() {
                let _ = append_workspace(&app, session, &name, Some(workspace));
            }
        },
    );
    ready(
        show_view.into_js_value(),
        add_sample.into_js_value(),
        add_message.into_js_value(),
        set_attachment.into_js_value(),
        save_remote.into_js_value(),
        set_remote_connection.into_js_value(),
        remove_remote.into_js_value(),
        add_workspace.into_js_value(),
    );
}
fn offline_window(comparison: bool, reference: bool) -> Result<AppWindow, slint::PlatformError> {
    let app = AppWindow::new()?;
    app.global::<ChatFormatting>()
        .on_markdown(|body| chat_markdown(&body));
    app.global::<ChatImages>().on_resolve(|_, _, _| -1);
    let replay = std::rc::Rc::new(std::cell::RefCell::new(recording::Replay::new()));
    let last = replay.borrow().last_index();
    app.set_replay_last(last);
    let weak = app.as_weak();
    app.on_show_recording({
        let replay = replay.clone();
        move |index| {
            if let Some(app) = weak.upgrade()
                && (0..=last).contains(&index)
            {
                let mut replay = replay.borrow_mut();
                replay.show(app.global::<Recording>(), index, reference);
                app.set_replay_index(replay.stats().index);
            }
        }
    });
    install_fixtures(&app, &UsageThresholds::default());
    install_session_summary(&app);
    install_local_actions(&app, comparison);
    #[cfg(target_arch = "wasm32")]
    {
        if comparison {
            connect_comparison(&app);
        }
        let weak = app.as_weak();
        let show = Closure::<dyn Fn(i32)>::own_aborting(move |index| {
            if let Some(app) = weak.upgrade() {
                app.invoke_show_recording(index);
            }
        });
        let weak = app.as_weak();
        let stats = Closure::<dyn Fn() -> String>::own_aborting(move || {
            let app = weak.upgrade().expect("running replay");
            let rec = app.global::<Recording>();
            let replay = replay.borrow();
            let s = replay.stats();
            format!(
                r#"{{"index":{},"decode_ms":{},"project_ms":{},"invalidated_rows":{},"uploaded_textures":{},"columns":{},"rows":{},"cell_width":{},"cell_height":{},"top_inset":{}}}"#,
                s.index,
                s.decode_ms,
                s.project_ms,
                s.invalidated_rows,
                s.uploaded_textures,
                rec.get_columns(),
                rec.get_rows(),
                rec.get_cell_width(),
                rec.get_cell_height(),
                app.get_grid_inset()
            )
        });
        let weak = app.as_weak();
        let open = Closure::<dyn Fn()>::own_aborting(move || {
            if let Some(app) = weak.upgrade() {
                app.invoke_show_view(0, 0);
                app.invoke_show_recording(0);
            }
        });
        replay_ready(
            show.into_js_value(),
            last,
            stats.into_js_value(),
            open.into_js_value(),
        );
    }
    Ok(app)
}

/// Creates the offline fixture window for a native host that owns its lifecycle.
pub fn offline_preview() -> Result<AppWindow, slint::PlatformError> {
    offline_window(false, false)
}

/// Runs the browser preview with its optional comparison and measurement bridges.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsError> {
    offline_window(is_comparison(), replay_reference())?.run()?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use slint::platform::{
        Platform, WindowAdapter, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };

    struct Headless;

    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    /// A software surface with a manual clock, so animations settle deterministically.
    struct Clocked {
        surface: Rc<MinimalSoftwareWindow>,
        now: Rc<Cell<Duration>>,
    }

    impl Platform for Clocked {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.surface.clone())
        }
        fn duration_since_start(&self) -> Duration {
            self.now.get()
        }
    }

    struct Frames {
        surface: Rc<MinimalSoftwareWindow>,
        now: Rc<Cell<Duration>>,
        width: u32,
        height: u32,
        pixels: Vec<slint::Rgb8Pixel>,
    }

    impl Frames {
        fn install(width: u32, height: u32) -> Self {
            let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            let now = Rc::new(Cell::new(Duration::ZERO));
            set_platform(Box::new(Clocked {
                surface: surface.clone(),
                now: now.clone(),
            }))
            .unwrap();
            surface.set_size(slint::PhysicalSize::new(width, height));
            Self {
                surface,
                now,
                width,
                height,
                pixels: vec![slint::Rgb8Pixel::default(); (width * height) as usize],
            }
        }

        fn settle(&mut self) {
            for _ in 0..40 {
                self.now.set(self.now.get() + Duration::from_millis(16));
                slint::platform::update_timers_and_animations();
                self.surface.draw_if_needed(|renderer| {
                    let _ = renderer.render(&mut self.pixels, self.width as usize);
                });
            }
        }

        /// Writes the frame as a PPM into `$BKPR_USAGE_SNAPSHOTS`, when set, for inspection.
        fn dump(&self, name: &str) {
            let Some(directory) = std::env::var_os("BKPR_USAGE_SNAPSHOTS") else {
                return;
            };
            let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
            for pixel in &self.pixels {
                out.extend([pixel.r, pixel.g, pixel.b]);
            }
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{name}.ppm")),
                out,
            )
            .unwrap();
        }
    }

    #[test]
    fn fixture_usage_details_close_with_back_and_escape_and_stay_on_the_overview() {
        let mut frames = Frames::install(393, 852);
        let app = offline_window(false, false).unwrap();
        app.show().unwrap();
        app.invoke_show_view(0, -1);
        frames.settle();
        let tiles = app.get_usage_accounts().row_data(0).unwrap();
        assert_eq!(tiles.row_count(), 3, "one tile per daemon Summary group");
        assert!(!app.get_usage_visible(), "collapsed tiles need no clock");
        frames.dump("app-overview");

        app.set_usage_open(2);
        frames.settle();
        assert!(app.get_usage_visible());
        frames.dump("app-open");
        app.invoke_back_invoked();
        frames.settle();
        assert_eq!(app.get_usage_open(), -1);
        assert!(
            app.get_handle_back(),
            "Back closed the details, not the page"
        );

        app.set_usage_open(0);
        frames.settle();
        app.set_usage_details_shown(true);
        frames.settle();
        frames.dump("app-open-sources");
        let text: SharedString = slint::platform::Key::Escape.into();
        app.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        app.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        frames.settle();
        assert_eq!(app.get_usage_open(), -1);
        app.set_usage_open(1);
        frames.settle();
        assert!(app.get_usage_visible(), "still on the overview");
        app.invoke_show_view(0, 0);
        frames.settle();
        assert_eq!(
            app.get_usage_open(),
            -1,
            "leaving the overview closes the details"
        );
    }

    #[test]
    fn foreground_usage_details_follow_the_workspaces_route() {
        let mut frames = Frames::install(430, 700);
        let view = ForegroundPane::new().unwrap();
        view.set_manual_connection(true);
        view.set_can_connect(true);
        view.set_route(CatalogRoute::Workspaces);
        view.set_usage_accounts(rows(vec![UsageAccountRow {
            provider: "Provider".into(),
            windows: rows(vec![UsageWindowRow {
                label: "Quota".into(),
                amounts: "25% used".into(),
                show_gauge: true,
                fraction: 0.25,
                level: UsageLevel::Normal,
                ..Default::default()
            }]),
            ..Default::default()
        }]));
        view.show().unwrap();
        frames.settle();
        assert!(!view.get_usage_visible());
        view.set_usage_open(0);
        frames.settle();
        assert!(view.get_usage_visible());
        view.invoke_back_invoked();
        frames.settle();
        assert_eq!(view.get_usage_open(), -1);
        assert_eq!(view.get_route(), CatalogRoute::Workspaces);
        view.set_usage_open(0);
        frames.settle();
        view.set_route(CatalogRoute::Sessions);
        frames.settle();
        assert_eq!(view.get_usage_open(), -1);
        assert!(!view.get_usage_visible());
    }

    #[test]
    fn fixture_attachment_state_is_local_to_each_thread() {
        set_platform(Box::new(Headless)).unwrap();
        let app = AppWindow::new().unwrap();
        install_fixtures(&app, &UsageThresholds::default());
        install_local_actions(&app, false);

        let thread = thread_row(0, 0).unwrap();
        let other = thread_row(0, 1).unwrap();
        let attachment = |thread: usize| {
            app.get_draft_attachments()
                .row_data(thread)
                .unwrap_or_default()
        };
        app.invoke_attach_sample(0, 0);
        assert_eq!(attachment(thread).as_str(), "design-notes.txt");
        assert_eq!(attachment(other).as_str(), "");
        app.invoke_attach_sample(0, 0);
        assert_eq!(
            attachment(thread).as_str(),
            "design-notes.txt|layout-preview.png"
        );
        app.invoke_clear_attachment(0, 0, "design-notes.txt".into());
        assert_eq!(attachment(thread).as_str(), "layout-preview.png");
        app.invoke_clear_attachment(0, 0, "".into());
        assert_eq!(attachment(thread).as_str(), "");
        app.invoke_attach_sample(0, 0);
        assert!(app.invoke_post_sample(0, 0, "Posted with fixture".into()));
        assert_eq!(attachment(thread).as_str(), "");
    }

    #[test]
    fn terminal_composer_grows_scrolls_and_submits_with_one_action() {
        let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        set_platform(Box::new(Clocked {
            surface: surface.clone(),
            now: clock.clone(),
        }))
        .unwrap();
        let view = ForegroundPane::new().unwrap();
        surface.set_size(slint::PhysicalSize::new(393, 873));
        view.set_manual_connection(true);
        view.set_can_connect(true);
        view.set_route(CatalogRoute::Pane);
        view.set_hardware_keyboard(false);
        view.set_terminal_input_enabled(true);
        view.set_pane_paused(false);
        let submitted = Rc::new(RefCell::new(Vec::<String>::new()));
        let recorded = submitted.clone();
        view.on_terminal_submit(move |text| {
            recorded.borrow_mut().push(text.to_string());
            true
        });
        view.show().unwrap();
        let mut pixels = vec![slint::Rgb8Pixel::default(); 393 * 873];
        let mut advance = |ms: u64| {
            clock.set(clock.get() + Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
            surface.draw_if_needed(|renderer| {
                let _ = renderer.render(&mut pixels, 393);
            });
        };
        let click = |x: f32, y: f32| {
            let position = slint::LogicalPosition::new(x, y);
            for event in [
                slint::platform::WindowEvent::PointerPressed {
                    position,
                    button: slint::platform::PointerEventButton::Left,
                },
                slint::platform::WindowEvent::PointerReleased {
                    position,
                    button: slint::platform::PointerEventButton::Left,
                },
            ] {
                view.window().dispatch_event(event);
            }
        };
        let type_text = |text: &str| {
            view.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.into() });
            view.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: text.into() });
        };
        advance(16);
        advance(400);
        let initial = view.get_terminal_viewport();
        assert!(initial.rows > 10);
        click(150.0, 833.0);
        advance(16);
        type_text("ls");
        advance(16);
        click(353.0, 833.0);
        advance(16);
        assert_eq!(submitted.borrow().as_slice(), ["ls".to_owned()]);
        advance(400);
        assert_eq!(view.get_terminal_viewport().rows, initial.rows);

        click(150.0, 833.0);
        advance(16);
        type_text("a\nb");
        advance(16);
        click(353.0, 833.0);
        advance(16);
        assert_eq!(submitted.borrow().last().map(String::as_str), Some("ab"));
        advance(400);

        click(150.0, 833.0);
        advance(16);
        type_text("abcd");
        for _ in 0..2 {
            view.window()
                .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                    text: slint::platform::Key::LeftArrow.into(),
                });
            view.window()
                .dispatch_event(slint::platform::WindowEvent::KeyReleased {
                    text: slint::platform::Key::LeftArrow.into(),
                });
        }
        type_text("x\ny");
        advance(16);
        type_text("Z");
        advance(16);
        click(353.0, 833.0);
        advance(16);
        assert_eq!(
            submitted.borrow().last().map(String::as_str),
            Some("abxyZcd")
        );
        advance(400);

        click(150.0, 833.0);
        advance(16);
        let draft = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone twentytwo twentythree twentyfour twentyfive twentysix twentyseven twentyeight twentynine thirty";
        type_text(draft);
        advance(16);
        let after_edit = view.get_terminal_viewport();
        for _ in 0..25 {
            advance(16);
            assert_eq!(
                view.get_terminal_viewport().rows,
                after_edit.rows,
                "composer growth must resize the pane once, on the edit frame"
            );
        }
        let grown = view.get_terminal_viewport();
        assert_eq!(grown.cols, initial.cols);
        assert!(
            grown.rows + 3 <= initial.rows,
            "terminal composer growth did not reduce pane rows: {} -> {}",
            initial.rows,
            grown.rows
        );
        view.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Return.into(),
            });
        advance(16);
        assert_eq!(submitted.borrow().last().map(String::as_str), Some(draft));
        advance(400);
        assert_eq!(view.get_terminal_viewport().rows, initial.rows);

        click(150.0, 833.0);
        advance(16);
        let token = "x".repeat(220);
        type_text(&token);
        advance(16);
        advance(400);
        let wrapped = view.get_terminal_viewport();
        assert!(
            wrapped.rows + 3 <= initial.rows,
            "an unbroken token must wrap and grow the composer: {} -> {}",
            initial.rows,
            wrapped.rows
        );
        view.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Return.into(),
            });
        advance(16);
        assert_eq!(
            submitted.borrow().last().map(String::as_str),
            Some(token.as_str())
        );
        advance(400);
        assert_eq!(view.get_terminal_viewport().rows, initial.rows);
    }

    #[test]
    fn offline_remote_hides_selected_sessions_until_reconnected() {
        set_platform(Box::new(Headless)).unwrap();
        let app = AppWindow::new().unwrap();
        install_fixtures(&app, &UsageThresholds::default());
        install_local_actions(&app, false);

        let remote = app
            .get_hosts()
            .iter()
            .find(|remote| remote.host.address == "devbox")
            .unwrap();
        let session = remote
            .sessions
            .iter()
            .find(|&index| app.get_attachment_flags().row_data(index as usize) == Some(false))
            .unwrap();
        assert!(app.invoke_set_attachment(session, true));

        let shown = || app.get_attached().iter().collect::<Vec<_>>();
        let before = shown();
        assert!(before.contains(&session));
        app.invoke_set_remote_connection(remote.id.clone(), false);
        assert_eq!(
            shown(),
            before
                .iter()
                .copied()
                .filter(|index| !remote.sessions.iter().any(|session| session == *index))
                .collect::<Vec<_>>(),
        );
        assert!(!app.invoke_set_attachment(session, false));
        assert!(
            app.get_attachment_flags()
                .row_data(session as usize)
                .unwrap()
        );

        app.invoke_set_remote_connection(remote.id, true);
        let mut restored = shown();
        let mut expected = before;
        restored.sort_unstable();
        expected.sort_unstable();
        assert_eq!(restored, expected);
    }
}
