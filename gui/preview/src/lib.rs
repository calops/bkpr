#![cfg(target_arch = "wasm32")]

use slint::{ComponentHandle as _, Model, ModelRc, SharedString, VecModel};
use std::net::{Ipv4Addr, Ipv6Addr};
use wasm_bindgen::prelude::*;

slint::include_modules!();

#[wasm_bindgen(js_namespace = ["window", "bkprPreviewBridge"])]
extern "C" {
    #[wasm_bindgen(js_name = isComparison)]
    fn is_comparison() -> bool;

    fn navigated(workspace: i32, pane: i32);

    fn created(workspace: i32, pane: i32, harness: i32);

    fn posted(workspace: i32, channel: i32, row: i32, text: &str);

    fn attachment_changed(session: i32, attached: bool);

    fn configured(address: &str, user: &str, port: &str);

    fn ready(
        show_view: JsValue,
        add_sample: JsValue,
        add_message: JsValue,
        set_attachment: JsValue,
        add_host: JsValue,
    );
}

const CHANNELS: i32 = 2;
const INITIAL_HOSTS: [&str; 2] = ["devbox", "buildbox"];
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
                PaneState::Idle => {}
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

    let hosts = INITIAL_HOSTS.map(|address| RemoteHost {
        address: address.into(),
        user: SAMPLE_USER.into(),
        port: i32::from(SAMPLE_PORT),
        sample: true,
    });
    app.set_host_sessions(rows(
        hosts
            .iter()
            .map(|host| discovered_sessions(app, host))
            .collect(),
    ));
    app.set_hosts(rows(Vec::from(hosts)));
}

fn discovered_sessions(app: &AppWindow, host: &RemoteHost) -> ModelRc<i32> {
    if !host.sample {
        return rows(Vec::new());
    }
    rows(
        app.get_sessions()
            .iter()
            .enumerate()
            .filter_map(|(index, session)| (session.host == host.address).then_some(index as i32))
            .collect(),
    )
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

fn configure_host(
    app: &AppWindow,
    address: &str,
    user: impl AsRef<str> + Into<SharedString>,
    port: &str,
) -> Result<(), &'static str> {
    let address = host_address(address)
        .ok_or("Enter a hostname or IP address, without a URL, user or port.")?;
    let username = user.as_ref();
    if username.is_empty()
        || username
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Enter an SSH user without spaces.");
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|&value| value != 0 && port.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or("Enter a port between 1 and 65535.")?;

    let hosts = app.get_hosts();
    let port_number = i32::from(port);
    if hosts.iter().any(|host| {
        host.address == address && host.user.as_str() == username && host.port == port_number
    }) {
        return Err("This host is already configured.");
    }

    let sample = username == SAMPLE_USER
        && port == SAMPLE_PORT
        && (INITIAL_HOSTS.contains(&address.as_str()) || address.as_str() == "lab.example.test");
    let host = RemoteHost {
        address,
        user: user.into(),
        port: port_number,
        sample,
    };
    let row = hosts.row_count();
    app.get_host_sessions()
        .insert_row(row, discovered_sessions(app, &host))
        .expect("host session model supports insertion");
    hosts
        .insert_row(row, host)
        .expect("configured host model supports insertion");
    Ok(())
}

fn set_session_attachment(app: &AppWindow, session: i32, desired: bool) -> Option<bool> {
    let index = usize::try_from(session).ok()?;
    let flags = app.get_attachment_flags();
    let current = flags.row_data(index)?;
    if !app
        .get_host_sessions()
        .iter()
        .any(|sessions| sessions.iter().any(|id| id == session))
    {
        return None;
    }
    if current == desired {
        return Some(false);
    }

    let attached = app.get_attached();
    if desired {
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
    flags.set_row_data(index, desired);
    Some(true)
}

fn install_local_actions(app: &AppWindow, comparison: bool) {
    install_hosts(app);

    let weak = app.as_weak();
    app.on_configure_host(move |address, user, port| {
        let Some(app) = weak.upgrade() else {
            return "Preview unavailable.".into();
        };
        let outbound = comparison.then(|| user.clone());
        if let Err(error) = configure_host(&app, &address, user, &port) {
            return error.into();
        }
        if let Some(user) = outbound {
            configured(&address, &user, &port);
        }
        SharedString::default()
    });

    let weak = app.as_weak();
    app.on_set_attachment(move |session, desired| {
        let Some(changed) = weak
            .upgrade()
            .and_then(|app| set_session_attachment(&app, session, desired))
        else {
            return false;
        };
        if changed && comparison {
            attachment_changed(session, desired);
        }
        true
    });

    let workspaces = app.get_workspaces().row_count();
    let threads = workspaces * CHANNELS as usize;
    app.set_added_panes(empty_lists(workspaces));
    app.set_posted_messages(empty_lists(threads));
    app.set_drafts(ModelRc::new(VecModel::from(vec![
        SharedString::default();
        threads
    ])));

    let weak = app.as_weak();
    app.on_create_sample(move |workspace, harness| {
        let Some(pane) = weak
            .upgrade()
            .and_then(|app| append_sample(&app, workspace, harness, None))
        else {
            return -1;
        };
        if comparison {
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
        let outbound = comparison.then(|| text.clone());
        let Some(row) = append_message(&app, thread, text, None) else {
            return false;
        };
        app.get_drafts()
            .set_row_data(thread, SharedString::default());
        if let Some(text) = outbound {
            posted(workspace, channel, row, &text);
        }
        true
    });
}

fn connect_comparison(app: &AppWindow) {
    app.on_navigated(navigated);
    let weak = app.as_weak();
    let show_view = Closure::<dyn Fn(i32, i32)>::own_aborting(move |workspace, pane| {
        if let Some(app) = weak.upgrade() {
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
    let add_host = Closure::<dyn Fn(String, String, String)>::own_aborting(
        move |address: String, user: String, port: String| {
            if let Some(app) = weak.upgrade() {
                let _ = configure_host(&app, &address, user, &port);
            }
        },
    );
    ready(
        show_view.into_js_value(),
        add_sample.into_js_value(),
        add_message.into_js_value(),
        set_attachment.into_js_value(),
        add_host.into_js_value(),
    );
}

/// Displays the preview and hands control back to the browser.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsError> {
    let app = AppWindow::new()?;
    install_session_summary(&app);
    let comparison = is_comparison();
    install_local_actions(&app, comparison);
    if comparison {
        connect_comparison(&app);
    }
    app.run()?;
    Ok(())
}
