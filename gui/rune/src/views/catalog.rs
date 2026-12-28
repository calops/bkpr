//! Sessions home, Manage sessions, the SSH host profile editor and Settings.

use super::{
    Bars, CatalogIdentity, CatalogStatus, Insets, catalog_header, catalog_page, catalog_status,
    pinned_back,
};
use crate::app::{AppState, ScrollPlace};
use crate::back::BackLayer;
use crate::icons;
use crate::model::{Conn, FaultKind, Load, Page, ProfileFields, Remote, Summary};
use crate::theme::{self, Palette};
use crate::ui::{
    action_surface, advanced_disclosure, announced, body, caps, card_reveal, divider, focus_next,
    form_field, form_heading, form_scroll, glass_button, host_label, icon_pill, mono, page_header,
    panel, pill, sans, section_title, server_name, spinner, switch, toggle,
};
use bkpr_foreground_transport::SessionEntry;
use rune::{El, col, row, text};

const CACHED_SESSIONS: &str = "Showing the last successful session list.";

/// What the connected remotes are doing, one line per remote.
fn connection_notice(s: &AppState) -> Vec<String> {
    s.model
        .remotes
        .iter()
        .filter(|remote| remote.enabled)
        .filter_map(|remote| {
            let label = remote.host.label();
            match &remote.conn {
                Conn::Probing | Conn::Connecting(_) | Conn::Retrying(_)
                    if remote.sessions.is_some() =>
                {
                    None
                }
                Conn::Probing => Some(format!("{label}: Reading SSH host fingerprint…")),
                Conn::Connecting(status) | Conn::Retrying(status) => {
                    Some(format!("{label}: {status}"))
                }
                Conn::Failed(fault) => Some(format!("{label}: {}", fault.message)),
                Conn::Connected => remote
                    .session_refresh_error
                    .as_ref()
                    .map(|message| format!("{label}: {CACHED_SESSIONS}\n{message}")),
                Conn::Off => None,
            }
        })
        .collect()
}

/// Sessions home.
pub fn home(s: &AppState, p: &Palette, insets: Insets) -> El {
    let mut children = vec![
        row()
            .w_full()
            .center_y()
            .child(page_header("Sessions", false, p).grow(1.0).min_w(0.0))
            .child(glass_button(
                "settings",
                &icons::SETTINGS,
                None,
                "Settings",
                p,
                |s: &mut AppState| s.act(|model| model.open_settings()),
            )),
    ];
    if !s.model.hosts_loaded {
        children.push(catalog_status("Opening saved remotes…", p).key("loading"));
    }
    if !s.model.push.notice.is_empty() {
        children.push(catalog_status(s.model.push.notice.clone(), p).key("notification-notice"));
    }
    let mut shown = 0;
    for remote in s.model.remotes.iter().filter(|remote| remote.enabled) {
        let offline = s.model.remote_offline(remote.id());
        for session in remote.shown() {
            shown += 1;
            children.push(session_card(remote, session, offline, p));
        }
    }
    let notices = connection_notice(s).join("\n");
    if shown == 0 && notices.is_empty() && s.model.hosts_loaded {
        children.push(
            body(
                "No attached sessions. Open Manage sessions to choose one.",
                15.0,
                p.secondary,
            )
            .key("empty"),
        );
    }
    if let Some(offline) = remote_offline_caption(s) {
        children.push(CatalogStatus::Offline(&offline).label(s.type_scale.get(), p));
    }
    if !notices.is_empty() {
        children.push(catalog_status(notices, p));
    }
    catalog_page(
        "home",
        ScrollPlace::Page(Page::Home),
        insets,
        None,
        children,
        Some(glass_button(
            "manage-sessions",
            &icons::SERVER,
            Some("Manage sessions"),
            "Manage sessions",
            p,
            |s: &mut AppState| s.act(|model| model.open_manage()),
        )),
        p,
    )
}

fn session_card(remote: &Remote, session: &SessionEntry, offline: bool, p: &Palette) -> El {
    let summary = remote.summaries.get(&session.session_id);
    let (status, notice) = match summary {
        None => ("Loading workspaces…", None),
        Some(Summary::Unavailable(notice)) if notice.is_empty() => ("Workspaces unavailable", None),
        Some(Summary::Unavailable(notice)) => ("Session refused", Some(notice.clone())),
        Some(Summary::Ready { workspaces, .. }) if workspaces.is_empty() => ("No workspaces", None),
        Some(Summary::Ready { .. }) => ("Running", None),
    };
    let status = if offline { "Offline" } else { status };
    let host = format!(
        "{}@{}",
        remote.host.profile.username(),
        remote.host.address()
    );
    let (remote_id, session_id) = (remote.id().to_owned(), session.session_id.clone());
    let open = {
        let (remote_id, session_id) = (remote_id.clone(), session_id.clone());
        move |s: &mut AppState| s.act(|model| model.open_session(&remote_id, &session_id, None))
    };
    let mut card = panel(p)
        .key(format!("session-{}-{}", remote.id(), session.session_id))
        .padding(3.0)
        .gap(2.0)
        .child(action_surface(
            row()
                .w_full()
                .h(78.0)
                .px(12.0)
                .gap(8.0)
                .center_y()
                .radius(theme::CARD_RADIUS - 3.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(host_label(host.clone(), offline, p))
                        .child(server_name(
                            text(session.name.clone())
                                .font(mono(20.0, 750.0))
                                .color(p.ink)
                                .truncate(),
                            offline,
                            p,
                        ))
                        .child(caps(status, p).font(mono(11.0, 700.0)).color(if offline {
                            p.error
                        } else {
                            p.muted
                        })),
                )
                .child(
                    text("›")
                        .font(sans(24.0, 400.0))
                        .color(p.muted)
                        .a11y_hidden(),
                ),
            &format!("open-session-{}", session.session_id),
            &format!(
                "Open session {}, {host}, {status}{}",
                session.name,
                notice
                    .as_ref()
                    .map(|notice| format!(", {notice}"))
                    .unwrap_or_default()
            ),
            true,
            p,
            open,
        ));
    if let Some(notice) = notice {
        card = card.child(body(notice, 12.0, p.error).key("notice").px(12.0).pb(8.0));
    }
    if let Some(
        summary @ Summary::Ready {
            session: runtime,
            workspaces,
            ..
        },
    ) = summary
        && !workspaces.is_empty()
    {
        card = card.child(divider(p).key("divider"));
        let chat_ready = !offline && remote.home_chat_ready(session, summary);
        const ROW_HEIGHT: f32 = 49.0;
        for (workspace_id, name, count) in workspaces {
            let (open_remote, open_session) = (remote_id.clone(), session_id.clone());
            let id = workspace_id.clone();
            let panes = if *count == 1 {
                "1 running pane".to_owned()
            } else {
                format!("{count} running panes")
            };
            let open = action_surface(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .h(ROW_HEIGHT)
                    .px(12.0)
                    .gap(2.0)
                    .justify_center()
                    .radius(theme::TILE_RADIUS)
                    .child(caption_line(
                        text(name.clone()).font(mono(13.0, 700.0)).color(p.ink),
                        19.0,
                    ))
                    .child(caption_line(
                        text(panes.clone()).font(sans(12.0, 400.0)).color(p.muted),
                        17.0,
                    )),
                &format!("open-workspace-{workspace_id}"),
                &format!(
                    "Open workspace {name} in {} on {host}, {panes}",
                    session.name
                ),
                true,
                p,
                move |s: &mut AppState| {
                    s.act(|model| model.open_session(&open_remote, &open_session, Some(&id)))
                },
            );
            let chat_label = format!(
                "Open workspace chat for {name} in {} on {host}",
                session.name
            );
            let (remote, session) = (remote_id.clone(), session_id.clone());
            let instance = runtime.session_instance_id.clone();
            let workspace = workspace_id.clone();
            let chat = icon_pill(
                &format!("home-chat-{workspace}-{instance}"),
                &icons::COMMENT,
                &chat_label,
                chat_ready,
                p,
                move |s: &mut AppState| {
                    s.act(|model| model.open_home_chat(&remote, &session, &instance, &workspace))
                },
            )
            .h(ROW_HEIGHT)
            .shrink_by(0.0)
            .opacity(if chat_ready { 1.0 } else { 0.5 });
            card = card.child(
                row()
                    .key(format!("workspace-row-{workspace_id}"))
                    .w_full()
                    .child(open)
                    .child(chat),
            );
        }
    }
    card
}

/// One elided line of a list row, centred in `height`.
fn caption_line(label: El, height: f32) -> El {
    row()
        .w_full()
        .h(height)
        .center_y()
        .child(label.truncate().min_w(0.0))
}

/// Manage sessions.
pub fn manage(s: &AppState, p: &Palette, insets: Insets) -> El {
    let model = &s.model;
    let mut children = vec![body(
        "Connect to saved remotes, then choose which sessions appear on Home. Detaching leaves them running.",
        14.0,
        p.secondary,
    )];
    if model.hosts_loaded && model.remotes.is_empty() {
        children.push(
            body(
                "No saved remotes. Add a remote to get started.",
                14.0,
                p.muted,
            )
            .key("no-remotes"),
        );
    }
    for remote in &model.remotes {
        children.push(host_card(s, remote, p));
    }
    if let Some((message, _)) = &model.message {
        children.push(body(message.clone(), 14.0, p.secondary).key("manage-message"));
    }
    children.push(key_panel(s, p));
    let offline = remote_offline_caption(s);
    let header = catalog_header(
        s,
        CatalogIdentity::Title("Manage sessions"),
        offline.as_deref().map(CatalogStatus::Offline),
        insets,
        p,
    );
    let add = model.can_save.then(|| {
        glass_button(
            "add-remote",
            &icons::ADD,
            Some("Add remote"),
            "Add remote",
            p,
            |s: &mut AppState, tx: &mut rune::Tx| {
                let entry = s.model.edit_remote(None);
                open_profile(s, tx, entry.as_ref());
            },
        )
    });
    catalog_page(
        "manage",
        ScrollPlace::Page(Page::Manage),
        insets,
        Some(header),
        children,
        add,
        p,
    )
}

fn remote_offline_caption(s: &AppState) -> Option<String> {
    let count = s
        .model
        .remotes
        .iter()
        .filter(|remote| s.model.remote_offline(remote.id()))
        .count();
    match count {
        0 => None,
        1 if s.model.remotes.len() == 1 => Some("Offline".to_owned()),
        count => Some(format!("{count} offline")),
    }
}

/// Fill the profile form from `entry` and put the cursor in its first field.
fn open_profile(s: &mut AppState, tx: &mut rune::Tx, entry: Option<&crate::hosts::HostEntry>) {
    let (address, user, binary, pin) = match entry {
        Some(entry) => (
            entry.address(),
            entry.profile.username().to_owned(),
            entry.profile.binary().to_owned(),
            entry.profile.pin_line().to_owned(),
        ),
        None => Default::default(),
    };
    s.address = rune::TextEdit::new(address);
    s.username = rune::TextEdit::new(user);
    s.binary = rune::TextEdit::new(binary);
    s.pin = rune::TextEdit::new(pin);
    s.flush();
    focus_next("address")(s, tx);
}

fn host_card(s: &AppState, remote: &Remote, p: &Palette) -> El {
    let model = &s.model;
    let id = remote.id().to_owned();
    let identity = remote.host.label();
    let connected = remote.connected();
    let cached = remote.sessions.is_some();
    let offline = model.remote_offline(&id);
    let refresh_error = remote.session_refresh_error.as_deref();
    let refreshing = remote.refreshing_sessions;
    let failed = matches!(remote.conn, Conn::Failed(_)) || refresh_error.is_some();
    let status = match &remote.conn {
        Conn::Connected if refreshing && refresh_error.is_some() => "Retrying list…",
        Conn::Connected if refresh_error.is_some() => "List refresh failed",
        Conn::Connected => "Connected",
        Conn::Failed(fault) if fault.kind == FaultKind::SessionList => "Session list failed",
        Conn::Failed(_) => "Connection failed",
        _ if offline => "Offline",
        Conn::Probing => "Reading SSH host fingerprint…",
        Conn::Connecting(message) | Conn::Retrying(message) => message.as_str(),
        Conn::Off if remote.enabled => "Waiting to connect",
        Conn::Off => "",
    };
    let busy = !cached
        && matches!(
            remote.conn,
            Conn::Probing | Conn::Connecting(_) | Conn::Retrying(_)
        );
    let message = match &remote.conn {
        Conn::Failed(fault) => fault.message.as_str(),
        Conn::Connected => refresh_error.unwrap_or_default(),
        _ => "",
    };
    let key_ready = model.credential().is_some();
    let editable = !model.editor.saving;
    let connectable = remote.enabled || (editable && key_ready);
    let address = host_label(remote.host.address(), offline, p);
    let mut header = col()
        .grow(1.0)
        .min_w(0.0)
        .child(
            if remote
                .sessions
                .as_ref()
                .is_some_and(|sessions| !sessions.is_empty())
            {
                address
            } else {
                server_name(address, offline, p)
            },
        )
        .child(
            text(remote.host.profile.username().to_owned())
                .font(mono(12.0, 400.0))
                .color(p.muted)
                .truncate(),
        );
    if !status.is_empty() {
        header = header.child(
            row()
                .key("connection-status")
                .gap(5.0)
                .center_y()
                .children(busy.then(|| spinner(14.0, p).key("spinner")))
                .child(
                    text(status.to_owned())
                        .key(format!("status-{id}"))
                        .font(sans(13.0, 400.0))
                        .color(if offline || (failed && !refreshing) {
                            p.error
                        } else if connected {
                            p.green
                        } else {
                            p.secondary
                        })
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    let mut retry = failed.then(|| {
        let retry_id = id.clone();
        pill(
            &format!("retry-{id}"),
            Some(&icons::RETRY),
            "Retry",
            true,
            editable && !refreshing,
            p,
            move |s: &mut AppState| s.act(|model| model.retry(&retry_id)),
        )
        .label(format!("Retry {identity}"))
    });
    let toggle_id = id.clone();
    let enabled = remote.enabled;
    let mut card = panel(p).key(format!("host-{id}")).padding(4.0).child(
        row()
            .key("header")
            .w_full()
            .h(if status.is_empty() { 46.0 } else { 63.0 })
            .pl(10.0)
            .gap(4.0)
            .center_y()
            .child(header)
            .children(if cached { retry.take() } else { None })
            .child(switch(
                &format!("connect-{id}"),
                &format!("Connect to {identity}"),
                enabled,
                connectable,
                p,
                move |s: &mut AppState| {
                    s.act(|model| model.toggle_connection(&toggle_id, !enabled))
                },
            )),
    );
    let confirming = model.confirm_delete.as_deref() == Some(id.as_str());
    let mut buttons: Vec<_> = retry.into_iter().collect();
    if remote.host.saved.is_some() {
        let edit_id = id.clone();
        buttons.push(
            pill(
                &format!("edit-{id}"),
                Some(&icons::EDIT),
                "Edit",
                false,
                editable && model.can_save,
                p,
                move |s: &mut AppState, tx: &mut rune::Tx| {
                    let entry = s.model.edit_remote(Some(&edit_id));
                    open_profile(s, tx, entry.as_ref());
                },
            )
            .label(format!("Edit remote {identity}")),
        );
        let delete_id = id.clone();
        buttons.push(
            pill(
                &format!("delete-{id}"),
                Some(&icons::TRASH),
                "Delete",
                false,
                editable && !confirming,
                p,
                move |s: &mut AppState| s.act(|model| model.confirm_delete(Some(&delete_id))),
            )
            .label(format!("Delete remote {identity}")),
        );
    }
    if !buttons.is_empty() {
        card = card.child(
            row()
                .key("actions")
                .w_full()
                .px(8.0)
                .gap(6.0)
                .justify_center()
                .flex_wrap()
                .children(buttons),
        );
    }
    let diagnostic =
        (!message.is_empty()).then(|| body(message, 13.0, p.error).key("message").px(10.0));
    if confirming {
        let remove_id = id.clone();
        card = card.child(
            col()
                .key("confirm-delete")
                .w_full()
                .px(10.0)
                .pb(5.0)
                .gap(4.0)
                .child(body(
                    "Delete remote? This disconnects it and removes its saved profile. Your device key and remote sessions are unchanged.",
                    13.0,
                    p.ink,
                ))
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .justify_center()
                        .child(pill(
                            "cancel-delete",
                            Some(&icons::CANCEL),
                            "Cancel",
                            false,
                            true,
                            p,
                            |s: &mut AppState| s.act(|model| model.confirm_delete(None)),
                        ).label(format!("Cancel deleting remote {identity}")))
                        .child(pill(
                            "confirm-delete",
                            Some(&icons::TRASH),
                            "Delete remote",
                            false,
                            true,
                            p,
                            move |s: &mut AppState| s.act(|model| model.delete_remote(&remove_id)),
                        ).label(format!("Confirm deleting remote {identity}"))),
                ),
        );
    }
    if let Some(sessions) = &remote.sessions {
        let stale = !connected || refreshing || refresh_error.is_some();
        card = card.child(divider(p).key("sessions-divider"));
        if sessions.is_empty() {
            let empty = if !connected || refresh_error.is_some() {
                "No sessions in the last successful list."
            } else {
                "No sessions on this host."
            };
            card = card.child(
                body(empty, 13.0, p.muted)
                    .key("no-sessions")
                    .px(12.0)
                    .py(10.0),
            );
        }
        for session in sessions {
            let attached = remote.picks.contains(&session.session_id);
            let (remote_id, session_id) = (id.clone(), session.session_id.clone());
            let running = session.running;
            card = card.child(
                toggle(
                    &format!("attach-{}", session.session_id),
                    &format!(
                        "{} on {identity}, {}",
                        session.name,
                        if running { "running" } else { "stopped" }
                    ),
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(8.0)
                        .center_y()
                        .child(
                            server_name(
                                text(session.name.clone())
                                    .font(sans(16.0, 650.0))
                                    .color(if running { p.ink } else { p.muted })
                                    .truncate(),
                                offline,
                                p,
                            )
                            .grow(1.0),
                        )
                        .child(
                            text(if running { "Running" } else { "Stopped" })
                                .font(sans(12.0, 400.0))
                                .color(p.muted),
                        ),
                    attached,
                    running && !stale,
                    p,
                    move |s: &mut AppState| {
                        s.act(|model| model.toggle_session(&remote_id, &session_id, !attached))
                    },
                )
                .w_full()
                .h(48.0)
                .pl(12.0),
            );
        }
    }
    if cached && failed {
        card = card.child(
            body(CACHED_SESSIONS, 13.0, p.muted)
                .key("cached-sessions")
                .px(12.0)
                .pt(8.0),
        );
    }
    card.children(diagnostic)
}

fn key_panel(s: &AppState, p: &Palette) -> El {
    let model = &s.model;
    let key = match &model.key {
        Load::Ready(key) => key.clone(),
        _ => None,
    };
    let error = matches!(model.key, Load::Failed(_));
    let busy = model.key_busy || matches!(model.key, Load::Loading | Load::Idle);
    let ready = key.is_some() && !busy;
    let can_forget = model.can_forget_key();
    let mut card = panel(p)
        .key("device-key")
        .padding(10.0)
        .gap(4.0)
        .child(section_title("Device SSH key", p));
    if let Some(public) = key.as_ref().and_then(|key| key.public_line.clone()) {
        // Fill every line: the space after the algorithm name is not a better place to break.
        let algorithm = 0..public.find(' ').map_or(0, |space| space + 2);
        card = card.child(
            text(public)
                .key("device-public-key")
                .label("Device SSH public key")
                .font(mono(14.0, 400.0))
                .color(p.secondary)
                .wrap_anywhere()
                .no_wrap_range(algorithm)
                .selectable(true),
        );
    }
    if let Some(key) = &key {
        card = card
            .child(section_title("Fingerprint", p).key("fingerprint-title"))
            .child(
                text(key.fingerprint.clone())
                    .key("device-fingerprint")
                    .font(mono(13.0, 400.0))
                    .color(p.secondary)
                    .wrap_anywhere(),
            );
    }
    if let Load::Failed(reason) = &model.key {
        card = card.child(body(reason.clone(), 13.0, p.error).key("key-error"));
    }
    let mut buttons = Vec::new();
    if let Some(public) = key.as_ref().and_then(|key| key.public_line.clone()) {
        buttons.push(pill(
            "copy-public-key",
            Some(&icons::COPY),
            "Copy public key",
            false,
            !busy,
            p,
            move |s: &mut AppState, tx: &mut rune::Tx| {
                tx.copy(public.clone());
                s.model.show_toast("Public key copied");
            },
        ));
    }
    if !ready && (model.can_create_key || error) {
        let caption = if busy {
            "Opening key…"
        } else if error {
            "Reload key"
        } else {
            "Create device key"
        };
        buttons.push(pill(
            "manage-key",
            Some(if error { &icons::RETRY } else { &icons::KEY }),
            caption,
            false,
            !busy && !model.active(),
            p,
            |s: &mut AppState| s.act(|model| model.manage_key()),
        ));
    }
    if can_forget {
        buttons.push(
            pill(
                "delete-key",
                Some(&icons::TRASH),
                "Delete key",
                false,
                true,
                p,
                |s: &mut AppState| s.act(|model| model.toggle_forget(true)),
            )
            .label("Delete device SSH key"),
        );
    }
    if !buttons.is_empty() {
        card = card.child(
            row()
                .key("key-actions")
                .w_full()
                .gap(6.0)
                .justify_center()
                .flex_wrap()
                .children(buttons),
        );
    }
    let confirming = model.confirm_forget && can_forget;
    let active = model.active();
    let mut confirm = row().w_full().gap(6.0).justify_center().child(pill(
        "cancel-forget",
        Some(&icons::CANCEL),
        "Cancel",
        false,
        confirming,
        p,
        |s: &mut AppState| s.act(|model| model.toggle_forget(false)),
    ));
    if !active {
        confirm = confirm.child(pill(
            "confirm-forget",
            Some(&icons::TRASH),
            "Confirm deletion",
            false,
            confirming,
            p,
            |s: &mut AppState| s.act(|model| model.forget_key()),
        ));
    }
    let warning = col()
        .w_full()
        .gap(5.0)
        .child(announced(body(
            if active {
                "Disconnect your remotes before deleting this device’s SSH key."
            } else if model.key_absence_unconfirmed() {
                "Try Reload key first. Deleting removes the public export and permanently deletes the device key if it still exists. It also clears remote and session switches. Saved hosts stay. You’ll need to authorize a new key to reconnect."
            } else {
                "Permanently delete this device’s SSH key and clear its remote and session switches? Saved hosts stay. You’ll need to authorize a new key to reconnect."
            },
            13.0,
            p.ink,
        )))
        .child(confirm);
    card.child(card_reveal("confirm-forget-reveal", confirming, warning))
}

/// The SSH host profile editor.
pub fn profile(s: &AppState, p: &Palette, insets: Insets) -> El {
    let editor = &s.model.editor;
    let editing = editor.editing.is_some();
    let ready = !editor.saving && s.model.modal.is_none();
    let help = |label: &'static str| body(label, 13.0, p.muted);
    let options = col()
        .w_full()
        .gap(7.0)
        .child(form_field(
            &s.binary,
            "binary",
            "Remote Bkpr binary path",
            ready && editor.advanced,
            p,
            |s: &mut AppState| &mut s.binary,
            focus_next("pin"),
        ))
        .child(help(
            "Leave blank to run bkpr from the remote PATH, or enter an absolute path on the server.",
        ))
        .child(form_field(
            &s.pin,
            "pin",
            "Ed25519 public host key (optional)",
            ready && editor.advanced,
            p,
            |s: &mut AppState| &mut s.pin,
            focus_next("save-profile"),
        ))
        .child(help(
            "If you already have the server’s trusted OpenSSH public host key, paste the full ssh-ed25519 line. This is not your device’s SSH key.",
        ));
    let form = panel(p)
        .padding(14.0)
        .gap(12.0)
        .child(body(
            "Save this SSH endpoint on this device. Saving does not open a connection.",
            14.0,
            p.secondary,
        ))
        .child(
            announced(
                text(if editor.saving {
                    "Checking saved profile…"
                } else {
                    ""
                })
                .font(sans(13.0, 400.0))
                .color(p.muted),
            )
            .key("profile-busy")
            .h(18.0),
        )
        .child(form_field(
            &s.address,
            "address",
            "Address",
            ready,
            p,
            |s: &mut AppState| &mut s.address,
            focus_next("username"),
        ))
        .child(help(
            "Use a hostname or IP. SSH defaults to port 22; to specify a port, use host:port or [IPv6]:port.",
        ))
        .child(form_field(
            &s.username,
            "username",
            "SSH username",
            ready,
            p,
            |s: &mut AppState| &mut s.username,
            focus_next(if editor.advanced { "binary" } else { "advanced" }),
        ))
        .child(
            col()
                .w_full()
                .child(advanced_disclosure(
                    "advanced",
                    editor.advanced,
                    ready,
                    p,
                    |s: &mut AppState| s.act(|model| model.toggle_advanced()),
                ))
                .child(card_reveal("advanced-options", editor.advanced, options)),
        )
        .child(
            help(
                "Without a saved host key, the first connection asks you to compare the server’s fingerprint through a trusted channel.",
            )
            .key("pin-note"),
        )
        .children(editor.error.as_ref().map(|error| {
            announced(
                text(error.clone())
                    .key("profile-error")
                    .font(sans(14.0, 400.0))
                    .color(p.error)
                    .wrap_anywhere(),
            )
        }))
        .child(
            row()
                .key("profile-actions")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    pill(
                        "cancel-profile",
                        None,
                        "Cancel",
                        false,
                        ready,
                        p,
                        s.closes(BackLayer::Page),
                    )
                    .label("Cancel editing"),
                )
                .child(rune::el().grow(1.0))
                .child(pill(
                    "save-profile",
                    None,
                    if editing {
                        "Replace profile…"
                    } else {
                        "Save profile"
                    },
                    true,
                    ready,
                    p,
                    |s: &mut AppState| save_profile(s, false),
                )),
        );
    let heading = form_heading("SSH host profile", 26.0, 8.0, p);
    // The heading stays put with the back button; only the form under it scrolls.
    col()
        .w_full()
        .h_full()
        .child(
            col().w_full().pt(theme::BACK_INSET).items_center().child(
                row()
                    .w_full()
                    .max_w(super::COLUMN)
                    .px(theme::BACK_INSET)
                    .child(heading),
            ),
        )
        .child(form_scroll(
            "profile",
            super::COLUMN,
            col().padding(14.0).child(form),
            // The heading is between it and the status bar.
            Bars {
                top: 0.0,
                ..insets.bars
            },
            p,
        ))
        .child(pinned_back(
            "Back to manage sessions",
            super::COLUMN,
            p,
            s.closes(BackLayer::Page),
        ))
}

/// Validate and save the profile form; `confirmed` answers the replacement prompt.
pub fn save_profile(s: &mut AppState, confirmed: bool) {
    let fields = ProfileFields {
        address: &s.address.text,
        username: &s.username.text,
        binary: &s.binary.text,
        pin: &s.pin.text,
    };
    s.model.save_profile(&fields, confirmed);
    s.flush();
}
