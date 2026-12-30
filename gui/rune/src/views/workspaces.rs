//! The session's workspaces: workspace cards and pane rows.

use super::{CatalogIdentity, CatalogStatus, Insets, catalog_header, catalog_page, usage};
use crate::app::{AppState, ScrollPlace};
use crate::back::BackLayer;
use crate::icons;
use crate::model::{Creation, Visit};
use crate::theme::{self, Palette};
use crate::ui::{
    action_surface, announced, body, card_reveal, disabled_button, divider, glass_button, mono,
    panel, pill, sans, scaled_pill,
};
use bkpr_foreground_transport::{PaneEntry, WorkspaceEntry};
use rune::{Color, El, Icon, Tx, col, icon, row, text};
use std::hash::{DefaultHasher, Hash, Hasher};

/// The workspace overview of the current visit.
pub fn workspaces(s: &AppState, p: &Palette, insets: Insets) -> El {
    let Some(visit) = s.model.visit() else {
        return col();
    };
    let host = s
        .model
        .remote(&visit.remote)
        .map(|remote| remote.host.host_name());
    let title = visit
        .catalog
        .as_ref()
        .map_or(visit.session.name.as_str(), |catalog| {
            catalog.session.name.as_str()
        });
    let offline = s.model.remote_offline(&visit.remote);
    let ready = s.model.visit_ready();
    let can_create = s.model.creation_allowed();
    let mut children = Vec::new();
    if visit.catalog.is_none() {
        let message = if offline {
            "Workspaces haven't been loaded for this session."
        } else {
            "Loading workspaces…"
        };
        children.push(body(message, 15.0, p.secondary).key("workspaces-message"));
    }
    if let Some(catalog) = &visit.catalog {
        children.extend(usage::grid(s, &visit.usage, p, insets));
        if catalog.workspaces.is_empty() {
            children.push(
                body("No workspaces in this session.", 15.0, p.secondary).key("no-workspaces"),
            );
        }
        for workspace in &catalog.workspaces {
            children.push(workspace_card(
                s, visit, workspace, ready, can_create, insets, p,
            ));
        }
        children.extend(usage::notice(&visit.usage, p));
    }
    let notice = if offline {
        visit.status.as_deref()
    } else if visit.refreshing && visit.catalog.is_some() {
        None
    } else {
        s.model.overview_status(visit)
    };
    if let Some(notice) = notice {
        children.push(announced(
            body(notice, 13.0, p.secondary).key("workspaces-notice"),
        ));
    }
    let (creation, diagnostic) = match &visit.creation {
        Creation::Creating => (Some("Creating…"), None),
        Creation::Failed(error) => (Some("Creation failed"), Some(error.as_str())),
        Creation::Unknown(error) => (Some("Creation unconfirmed"), Some(error.as_str())),
        Creation::Idle => (None, None),
    };
    if let Some(error) = diagnostic {
        children.push(announced(body(error, 13.0, p.error).key("creation-error")));
    }
    let status = if offline {
        Some(CatalogStatus::Offline("Offline"))
    } else {
        creation.map(CatalogStatus::Creation)
    };
    let header = catalog_header(
        s,
        CatalogIdentity::Session { name: title, host },
        status,
        insets,
        p,
    );
    let create = visit.catalog.is_some().then(|| {
        let button = glass_button(
            "new-workspace",
            &icons::ADD,
            Some("New workspace"),
            "New workspace",
            p,
            |s: &mut AppState| {
                s.workspace_name.clear();
                s.act(|model| model.open_new_workspace());
            },
        );
        if can_create {
            button
        } else {
            disabled_button(button).opacity(0.6)
        }
    });
    catalog_page(
        "workspaces",
        ScrollPlace::Visit(visit.occurrence),
        insets,
        Some(header),
        children,
        create,
        p,
    )
}

/// The accent of a project, always the same one: the hash of the common Git directory.
fn project_tint(common_dir: &std::path::Path, p: &Palette) -> Color {
    let mut hasher = DefaultHasher::new();
    common_dir.hash(&mut hasher);
    match hasher.finish() % 3 {
        0 if p.dark => p.accent,
        0 => Color::srgb(0x005f87),
        1 if p.dark => p.info,
        1 => Color::srgb(0x8700af),
        _ if p.dark => p.green,
        _ => Color::srgb(0x005faf),
    }
}

fn status_of(pane: &PaneEntry) -> Option<(&'static str, bool)> {
    match pane.program_state.as_deref() {
        Some("working") => Some(("Running", true)),
        Some("blocked") => Some(("Waiting", true)),
        Some("done") => Some(("Done", true)),
        Some("error") => Some(("Error", true)),
        Some("idle") => Some(("Idle", false)),
        _ => None,
    }
}

fn status_tint(status: &str, p: &Palette) -> Color {
    match status {
        "Waiting" => p.amber,
        "Running" | "Done" => p.green,
        "Error" => p.error,
        _ => p.muted,
    }
}

fn heading_key(workspace: &str) -> String {
    format!("expand-{workspace}")
}

/// Position the verified alert workspace, even if its card is taller than the viewport.
pub(crate) fn reveal_alert(workspace: &str, tx: &mut Tx) {
    tx.scroll_center_in_instant("workspaces", heading_key(workspace));
}

fn workspace_card(
    s: &AppState,
    visit: &Visit,
    workspace: &WorkspaceEntry,
    ready: bool,
    can_create: bool,
    insets: Insets,
    p: &Palette,
) -> El {
    let id = workspace.workspace_id.clone();
    let expanded = visit.expanded.contains(&id);
    let count = workspace.panes.len();
    let mut projects: Vec<(String, Color)> = Vec::new();
    for pane in &workspace.panes {
        if let Some(repository) = &pane.repository
            && !projects.iter().any(|(name, _)| *name == repository.name)
        {
            projects.push((
                repository.name.clone(),
                project_tint(&repository.common_dir, p),
            ));
        }
    }
    let chat_id = id.clone();
    let toggle_id = id.clone();
    let narrow = insets.column < 260.0;
    let heading = row()
        .w_full()
        .h(44.0)
        .gap(if narrow { 5.0 } else { 9.0 })
        .center_y()
        .child(
            text(workspace.workspace_name.clone())
                .font(mono(if narrow { 16.0 } else { 18.0 }, 750.0))
                .color(p.ink)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            pill(
                &format!("chat-{id}"),
                Some(&icons::COMMENT),
                "Open chat",
                true,
                ready,
                p,
                move |s: &mut AppState| s.act(|model| model.open_chat(&chat_id)),
            )
            .label(format!("Open chat for {}", workspace.workspace_name)),
        );
    let mut meta = row()
        .w_full()
        .gap(if narrow { 5.0 } else { 9.0 })
        .center_y();
    for (name, tint) in projects {
        meta = meta.child(
            text(name)
                .font(mono(if narrow { 12.0 } else { 13.0 }, 650.0))
                .color(tint)
                .truncate()
                .min_w(0.0),
        );
    }
    meta = meta.child(rune::el().grow(1.0)).child(
        text(format!(
            "{count} running {}{}",
            if count == 1 { "pane" } else { "panes" },
            if expanded { " ▾" } else { " ▸" }
        ))
        .font(mono(12.0, 500.0))
        .color(p.muted),
    );
    let mut card = panel(p).key(format!("workspace-{id}")).padding(3.0).child(
        action_surface(
            row()
                .w_full()
                .items_start()
                .radius(theme::CARD_RADIUS - 3.0)
                .pl(9.0)
                .pr(if narrow { 8.0 } else { 11.0 })
                .pt(if insets.compact { 4.0 } else { 6.0 })
                .pb(8.0)
                .gap(if narrow { 4.0 } else { 8.0 })
                .child(icon(&icons::HIVE, 17.0).color(p.secondary).mt(13.0))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(heading)
                        .child(meta),
                ),
            &heading_key(&id),
            &format!(
                "{} {}",
                if expanded { "Collapse" } else { "Expand" },
                workspace.workspace_name
            ),
            true,
            p,
            move |s: &mut AppState| s.act(|model| model.toggle_workspace(&toggle_id)),
        )
        .expanded(expanded),
    );
    let mut reveal = col().w_full().child(divider(p).key("divider"));
    {
        for pane in &workspace.panes {
            reveal = reveal.child(pane_row(pane, insets.compact, ready, p));
        }
        if workspace.panes.is_empty() {
            reveal = reveal.child(
                text("No running panes in this workspace.")
                    .key("no-panes")
                    .font(sans(13.0, 400.0))
                    .color(p.muted)
                    .h(45.0)
                    .w_full()
                    .align(rune::Align::Center)
                    .align_y(rune::Align::Center),
            );
        }
        reveal = reveal.child(creation_actions(s, workspace, can_create, insets, p));
    }
    card = card.child(card_reveal(&format!("reveal-{id}"), expanded, reveal));
    card
}

fn creation_actions(
    s: &AppState,
    workspace: &WorkspaceEntry,
    enabled: bool,
    insets: Insets,
    p: &Palette,
) -> El {
    let id = &workspace.workspace_id;
    let shell_id = id.clone();
    let agent_id = id.clone();
    let name = &workspace.workspace_name;
    let scale = s.type_scale.get();
    let shell = scaled_pill(
        &format!("new-shell-{id}"),
        Some(&icons::TERMINAL),
        "New shell",
        enabled,
        scale,
        p,
        s.on_layer(BackLayer::Page, move |s| {
            s.act(|model| model.new_shell(&shell_id))
        }),
    )
    .label(format!("New shell in {name}"));
    let agent = scaled_pill(
        &format!("new-agent-{id}"),
        Some(&icons::BEE),
        "New agent",
        enabled,
        scale,
        p,
        s.on_layer(BackLayer::Page, move |s| {
            s.act(|model| model.open_new_agent(&agent_id));
        }),
    )
    .label(format!("New agent in {name}"));
    let controls = if insets.column < 48.0 + 181.0 * scale {
        col()
            .child(row().w_full().justify_center().child(shell))
            .child(row().w_full().justify_center().child(agent))
    } else {
        row().gap(8.0).justify_center().child(shell).child(agent)
    };
    controls
        .key("creation-actions")
        .w_full()
        .min_h(53.0)
        .pt(4.0)
        .pb(5.0)
}

fn pane_row(pane: &PaneEntry, compact: bool, ready: bool, p: &Palette) -> El {
    let tint = pane.repository.as_ref().map_or(p.secondary, |repository| {
        project_tint(&repository.common_dir, p)
    });
    let harness = pane.harness;
    let status = status_of(pane);
    let branch = pane
        .repository
        .as_ref()
        .and_then(|repository| repository.branch.clone());
    let glyph: &'static Icon = if harness.is_some() {
        &icons::BEE
    } else {
        &icons::TERMINAL
    };
    let mut label = pane.title.clone();
    if !pane.window_name.is_empty() {
        label.push_str(&format!(", window {}", pane.window_name));
    }
    if let Some(kind) = harness {
        label.push_str(&format!(", {}", kind.display_name()));
    }
    if let Some((status, _)) = status {
        label.push_str(&format!(", {status}"));
    }
    if let Some(branch) = &branch {
        label.push_str(&format!(", branch {branch}"));
    }
    let mut title = row().w_full().h(22.0).gap(6.0).center_y().child(
        text(pane.title.clone())
            .font(mono(15.0, 650.0))
            .color(p.ink)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    if let Some((status, active)) = status {
        title = title.child(
            row()
                .w(65.0)
                .gap(5.0)
                .center_y()
                .child(
                    rune::el()
                        .size(5.0, 5.0)
                        .radius(1.0)
                        .fill(status_tint(status, p)),
                )
                .child(text(status).font(mono(12.0, 400.0)).color(if active {
                    p.ink
                } else {
                    p.muted
                })),
        );
    }
    let mut metadata = row().w_full().h(16.0).gap(4.0).center_y();
    if branch.is_some() {
        metadata = metadata.child(icon(&icons::GIT_BRANCH, 13.0).color(p.muted));
    }
    metadata = metadata.child(
        text(branch.unwrap_or_else(|| pane.window_name.clone()))
            .font(mono(12.0, 400.0))
            .color(p.muted)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    if let Some(kind) = harness {
        metadata = metadata.child(icons::harness(kind, 14.0, p.secondary, p.dark));
        if let Some(model) = pane.model.as_deref() {
            let caption = model.display_name();
            label.push_str(", ");
            label.push_str(caption);
            metadata = metadata.child(
                text(caption.to_owned())
                    .key("model")
                    .font(sans(12.0, 400.0))
                    .color(p.secondary)
                    .truncate()
                    .shrink()
                    .min_w(0.0)
                    .a11y_hidden(),
            );
        }
    }
    let height = if compact { 49.0 } else { 53.0 };
    let pane_id = pane.pane_id.clone();
    let content = row()
        .w_full()
        .h(height)
        .radius(theme::CARD_RADIUS)
        .pl(9.0)
        .pr(11.0)
        .gap(9.0)
        .center_y()
        .child(
            row()
                .size(30.0, 30.0)
                .radius(10.0)
                .fill(tint.alpha(if p.dark { 0.13 } else { 0.07 }))
                .center()
                .child(icon(glyph, 15.0).color(tint)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(title)
                .child(metadata),
        );
    action_surface(
        content,
        &format!("pane-{}", pane.pane_id),
        &label,
        ready,
        p,
        move |s: &mut AppState| s.act(|model| model.open_pane(&pane_id)),
    )
}
