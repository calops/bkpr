//! The session's workspaces: workspace cards and pane rows (`workspaces.slint`, the workspace
//! layer of `foreground-catalog.slint`).

use super::{Insets, catalog_status, floating, pinned_back, scene, usage};
use crate::app::{AppState, ScrollPlace};
use crate::back::BackLayer;
use crate::icons;
use crate::model::{Creation, Visit};
use crate::theme::{self, Palette};
use crate::ui::{
    action_surface, body, card_reveal, divider, glass_button, mono, page_header, panel, pill, sans,
};
use bkpr_foreground_transport::{PaneEntry, WorkspaceEntry};
use bkpr_protocol::HarnessKind;
use rune::{Color, El, Icon, col, icon, row, text};
use std::hash::{DefaultHasher, Hash, Hasher};

/// The workspace overview of the current visit.
pub fn workspaces(s: &AppState, p: &Palette, insets: Insets) -> El {
    let Some(visit) = s.model.visit() else {
        return col();
    };
    let host = s
        .model
        .remote(&visit.remote)
        .map(|remote| remote.host.host_name())
        .unwrap_or_default();
    let title = visit.catalog.as_ref().map_or_else(
        || visit.session.name.clone(),
        |catalog| catalog.session.name.clone(),
    );
    let mut children = vec![page_header(&title, true, Some(host), p)];
    if visit.catalog.is_none() {
        children.push(body("Loading workspaces…", 15.0, p.secondary).key("workspaces-message"));
    }
    if let Some(catalog) = &visit.catalog {
        children.extend(usage::grid(s, &visit.usage, p, insets));
        if catalog.workspaces.is_empty() {
            children.push(
                body("No workspaces in this session.", 15.0, p.secondary).key("no-workspaces"),
            );
        }
        let creating = visit.creation == Creation::Creating;
        for workspace in &catalog.workspaces {
            children.push(workspace_card(visit, workspace, creating, insets, p));
        }
    }
    let mut page = col()
        .w_full()
        .h_full()
        .child(scene(
            "workspaces",
            ScrollPlace::Visit(visit.occurrence),
            insets,
            true,
            true,
            children,
            p,
        ))
        .child(pinned_back(
            "Back to sessions",
            super::COLUMN,
            p,
            s.closes(BackLayer::Page),
        ));
    let create = visit.catalog.is_some().then(|| {
        glass_button(
            "new-workspace",
            &icons::ADD,
            Some("New workspace"),
            "New workspace",
            p,
            |s: &mut AppState| {
                s.workspace_name.clear();
                s.act(|model| model.open_new_workspace());
            },
        )
    });
    let status = match &visit.creation {
        Creation::Creating => Some("Creating…"),
        Creation::Failed(error) => Some(error.as_str()),
        // The New workspace page shows the cause too.
        Creation::Unknown(error) => error.lines().next(),
        Creation::Idle => s.model.overview_status(visit),
    };
    page = page.child(floating(
        create,
        status.map(|status| catalog_status(status, p)),
        insets,
    ));
    page
}

/// Production's deterministic project accent: the hash of the common Git directory.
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

/// A harness's bundled mark.
#[derive(Clone, Copy)]
enum Mark {
    Tinted(&'static Icon),
    Opencode,
}

impl Mark {
    fn draw(self, size: f32, tint: Color, p: &Palette) -> El {
        match self {
            Self::Tinted(glyph) => icon(glyph, size).color(tint),
            Self::Opencode => icons::opencode(size, p.dark),
        }
    }
}

fn harness(kind: Option<HarnessKind>) -> Option<(&'static str, Mark)> {
    let bee = Mark::Tinted(&icons::BEE);
    Some(match kind? {
        HarnessKind::Claude => ("Claude", Mark::Tinted(&icons::CLAUDE)),
        HarnessKind::Codex => ("Codex", Mark::Tinted(&icons::OPENAI)),
        HarnessKind::Omp => ("Omp", Mark::Tinted(&icons::PI)),
        HarnessKind::Pi => ("Pi", Mark::Tinted(&icons::PI)),
        HarnessKind::Agy => ("Antigravity", bee),
        HarnessKind::Opencode => ("OpenCode", Mark::Opencode),
        HarnessKind::Cursor => ("Cursor", bee),
        HarnessKind::Copilot => ("Copilot", bee),
        HarnessKind::Aider => ("Aider", bee),
        HarnessKind::Cline => ("Cline", bee),
        HarnessKind::Goose => ("Goose", bee),
    })
}

fn workspace_card(
    visit: &Visit,
    workspace: &WorkspaceEntry,
    creating: bool,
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
                true,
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
            &format!("expand-{id}"),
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
            reveal = reveal.child(pane_row(pane, insets.compact, p));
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
        let shell_id = id.clone();
        reveal = reveal.child(
            row()
                .key("new-shell")
                .w_full()
                .h(53.0)
                .pt(4.0)
                .pb(5.0)
                .justify_center()
                .child(
                    pill(
                        &format!("new-shell-{id}"),
                        Some(&icons::TERMINAL),
                        "New shell",
                        false,
                        !creating,
                        p,
                        move |s: &mut AppState| s.act(|model| model.new_shell(&shell_id)),
                    )
                    .label(format!("New shell in {}", workspace.workspace_name)),
                ),
        );
    }
    card = card.child(card_reveal(&format!("reveal-{id}"), expanded, reveal));
    card
}

fn pane_row(pane: &PaneEntry, compact: bool, p: &Palette) -> El {
    let tint = pane.repository.as_ref().map_or(p.secondary, |repository| {
        project_tint(&repository.common_dir, p)
    });
    let harness = harness(pane.harness);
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
    if let Some((name, _)) = harness {
        label.push_str(&format!(", {name}"));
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
    let mut metadata = row().w_full().h(16.0).gap(6.0).center_y().child(
        text(branch.unwrap_or_else(|| pane.window_name.clone()))
            .font(mono(12.0, 400.0))
            .color(p.muted)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    if let Some((name, glyph)) = harness {
        metadata = metadata.child(
            row()
                .min_w(65.0)
                .gap(4.0)
                .center_y()
                .child(glyph.draw(14.0, p.secondary, p))
                .child(text(name).font(mono(12.0, 400.0)).color(p.secondary)),
        );
    }
    let pane_id = pane.pane_id.clone();
    let content = row()
        .w_full()
        .h(if compact { 49.0 } else { 53.0 })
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
        true,
        p,
        move |s: &mut AppState| s.act(|model| model.open_pane(&pane_id)),
    )
}
