//! Remote verification and password dialogs, the
//! profile replacement confirmation, the New workspace page and the consent dialog.

use super::{Insets, framed, pinned_back};
use crate::app::AppState;
use crate::back::BackLayer;
use crate::consent::PromptId;
use crate::glass_plan::Layer;
use crate::icons;
use crate::model::{AgentChoices, AgentPicker, Modal};
use crate::motion;
use crate::theme::{self, Palette};
use crate::ui::{
    BAR_FADES, Dialog, DialogLook, DialogPlace, action_surface, actions, announced, begins, body,
    checkbox, form_field, form_heading, form_scroll, in_view_between, modal, mono, panel, pill,
    sans, scaled_pill, scroll_view, section_title, spinner,
};
use rune::{El, ElementInfo, Runtime, col, row, text};

/// The open remote or profile dialog, if any.
pub fn modal_view(s: &AppState, p: &Palette, insets: Insets) -> Option<Dialog> {
    let endpoint_line = |endpoint: String| {
        text(endpoint)
            .font(sans(13.0, 400.0))
            .color(p.secondary)
            .wrap_anywhere()
    };
    let mut look = DialogLook {
        place: DialogPlace::Center,
        fades_with_scrim: true,
        closes_beside: false,
    };
    let shown = s.model.modal.as_ref()?;
    let on = |act: fn(&mut AppState)| s.on_layer(BackLayer::Modal, act);
    let close = s.closes(BackLayer::Modal);
    // Another form is another dialog, with nothing of the last one's pose, focus or presses.
    let surface = form_key(shown);
    let content = match shown {
        Modal::Verify { remote, key, .. } => {
            let endpoint = s
                .model
                .remote(remote)
                .map(|remote| remote.host.label())
                .unwrap_or_default();
            col()
                .w_full()
                .gap(10.0)
                .padding(14.0)
                .child(section_title("Verify SSH host", p))
                .child(endpoint_line(endpoint))
                .child(body("Ed25519 host fingerprint", 13.0, p.secondary))
                .child(
                    announced(text(key.fingerprint.clone()))
                        .key(decision_key(&surface))
                        .font(mono(13.0, 400.0))
                        .color(p.ink)
                        .wrap_anywhere()
                        .selectable(true),
                )
                .child(body(
                    "Compare this fingerprint with the one from your server administrator or server console. Trust it only if they match.",
                    13.0,
                    p.secondary,
                ))
                .child(actions([
                    pill("cancel-trust", None, "Cancel", false, true, p, on(|s| s.act(|model| model.resolve_verification(false))))
                    .label("Cancel host verification")
                    .autofocus(),
                    pill(
                        "trust",
                        None,
                        "Trust and connect",
                        true,
                        s.model.credential().is_some() && !s.model.editor.saving,
                        p,
                        s.on_approval(BackLayer::Modal, |s| {
                            s.act(|model| model.resolve_verification(true));
                        }),
                    ),
                ]))
        }
        Modal::Password {
            remote, install, ..
        } => {
            let endpoint = s
                .model
                .remote(remote)
                .map(|remote| remote.host.label())
                .unwrap_or_default();
            let can_install = s.model.credential().is_some();
            let mut content = col()
                .w_full()
                .gap(10.0)
                .padding(14.0)
                .child(section_title("SSH password", p))
                .child(endpoint_line(endpoint).key(decision_key(&surface)))
                .child(body(
                    "The password is never saved. If you don’t install the public key, you’ll need to enter your password again on your next visit.",
                    13.0,
                    p.secondary,
                ))
                .child(
                    form_field(
                        &s.password,
                        "password",
                        "Password",
                        true,
                        p,
                        |s: &mut AppState| &mut s.password,
                        |s, tx| {
                            if !s.password.text.is_empty() {
                                tx.focus("connect-password", true);
                            }
                        },
                    ),
                );
            if can_install {
                content = content.child(checkbox(
                    "install-key",
                    "Install this device’s public key for future connections",
                    *install,
                    p,
                    on(|s| s.act(|model| model.toggle_install())),
                ));
            }
            content.child(actions([
                pill(
                    "cancel-password",
                    None,
                    "Cancel",
                    false,
                    true,
                    p,
                    close.clone(),
                )
                .label("Cancel SSH password setup")
                .autofocus(),
                pill(
                    "connect-password",
                    None,
                    "Connect",
                    true,
                    !s.password.text.is_empty(),
                    p,
                    on(submit_password),
                ),
            ]))
        }
        Modal::ReplaceProfile { .. } => {
            look = DialogLook {
                place: DialogPlace::Bottom,
                fades_with_scrim: false,
                closes_beside: true,
            };
            col()
                .w_full()
                .padding(14.0)
                .gap(10.0)
                .child(
                    body(
                        "Replace this saved SSH profile? This updates its endpoint and trusted public key on this device.",
                        14.0,
                        p.ink,
                    )
                    .key(decision_key(&surface)),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .child(
                            pill("keep-editing", None, "Keep editing", false, true, p, close.clone())
                                .autofocus(),
                        )
                        .child(rune::el().grow(1.0))
                        .child(
                            pill("replace-profile", None, "Replace", true, true, p, on(|s| super::catalog::save_profile(s, true)))
                            .label("Confirm replacement of the saved SSH profile"),
                        ),
                )
        }
        Modal::NewWorkspace { .. } => return None,
        Modal::NewAgent { picker, .. } => new_agent(s, picker, &surface, p),
    };
    Some(modal(
        &surface,
        look,
        scroll_view("remote-modal-scroll", f32::MAX, content, p),
        p,
        insets,
        s.travel(BackLayer::Modal),
        close,
    ))
}

fn new_agent(s: &AppState, picker: &AgentPicker, surface: &str, p: &Palette) -> El {
    let scale = s.type_scale.get();
    let mut content = col()
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(body("New agent", 18.0 * scale, p.ink).key("new-agent-title"))
        .child(
            body(
                format!("Start an agent in {}.", picker.workspace_name),
                14.0 * scale,
                p.secondary,
            )
            .key(decision_key(surface)),
        );
    let status = match &picker.choices {
        AgentChoices::Loading(_) => Some(("Checking the host for managed harnesses…", p.secondary)),
        AgentChoices::Ready(kinds) if kinds.is_empty() => Some((
            "No managed harnesses are available to this client.",
            p.secondary,
        )),
        AgentChoices::Ready(kinds) => {
            for &kind in kinds {
                let name = kind.display_name();
                let key = format!("start-agent-{}", kind.as_str());
                content = content.child(action_surface(
                    row()
                        .w_full()
                        .min_h(44.0)
                        .padding(8.0)
                        .radius(8.0)
                        .gap(10.0)
                        .center_y()
                        .child(icons::harness(kind, 18.0 * scale, p.secondary, p.dark))
                        .child(body(name, 15.0 * scale, p.ink).grow(1.0).min_w(0.0)),
                    &key,
                    &format!("Start {name}"),
                    true,
                    p,
                    s.on_layer(BackLayer::Modal, move |s| {
                        s.act(|model| model.start_agent(kind))
                    }),
                ));
            }
            None
        }
        AgentChoices::Starting => Some(("Starting agent…", p.secondary)),
        AgentChoices::Confirmed(_) => Some(("Agent started.", p.secondary)),
        AgentChoices::Failed(error) => Some((error.as_str(), p.error)),
    };
    if let Some((message, color)) = status {
        content = content.child(announced(
            body(message, 14.0 * scale, color).key("managed-harness-status"),
        ));
    }
    content.child(actions([scaled_pill(
        "close-agent-picker",
        None,
        "Close",
        true,
        scale,
        p,
        s.closes(BackLayer::Modal),
    )
    .autofocus()]))
}

fn submit_password(s: &mut AppState) {
    let password = std::mem::take(&mut s.password.text);
    s.password.clear();
    if !password.is_empty() {
        s.act(|model| model.submit_password(password));
    }
}

fn create_workspace(s: &mut AppState) {
    let name = s.workspace_name.text.clone();
    s.act(|model| model.create_workspace(&name));
}

/// The New workspace page, shown over the session's workspaces.
pub fn new_workspace(s: &AppState, p: &Palette, insets: Insets) -> Option<El> {
    let modal = s.model.modal.as_ref()?;
    let Modal::NewWorkspace { error, .. } = modal else {
        return None;
    };
    let visit = s.model.visit()?;
    let creating = matches!(visit.creation, crate::model::Creation::Creating);
    let session = visit.catalog.as_ref().map_or_else(
        || visit.session.name.clone(),
        |catalog| catalog.session.name.clone(),
    );
    let surface = form_key(modal);
    let create = s.on_layer(BackLayer::NewWorkspace, create_workspace);
    let submit = create.clone();
    let mut form = panel(p)
        .padding(14.0)
        .gap(12.0)
        .child(
            body(
                format!("Add a workspace to {session} with its default shell."),
                14.0,
                p.secondary,
            )
            .key(decision_key(&surface)),
        )
        .child(form_field(
            &s.workspace_name,
            "workspace-name",
            "Workspace name",
            !creating,
            p,
            |s: &mut AppState| &mut s.workspace_name,
            move |s, _| submit(s),
        ));
    if let Some(error) = error.as_deref().or_else(|| visit.creation.error()) {
        form = form.child(announced(
            body(error, 15.0, p.ink).key("new-workspace-error"),
        ));
    }
    form = form.child(
        row().w_full().justify_end().child(
            pill(
                "create-workspace",
                Some(&icons::ADD),
                if creating { "Creating…" } else { "Create" },
                true,
                !creating,
                p,
                create,
            )
            .label("Create workspace"),
        ),
    );
    // A page above the session's workspaces, so it moves as a route does.
    Some(motion::route_page(
        col()
            .key(surface)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(p.backdrop)
            .role("dialog")
            .label("New workspace")
            // The session's page shows beside it while Back carries it, and must take no input.
            .modal(false, s.closes(BackLayer::NewWorkspace))
            .children(begins(Layer::Cover, p))
            .child(
                framed(
                    col()
                        .child(form_scroll(
                            "new-workspace-form",
                            f32::MAX,
                            col()
                                .padding(theme::BACK_INSET)
                                .gap(14.0)
                                .child(form_heading("New workspace", 24.0, 10.0, p))
                                .child(form),
                            insets.bars,
                            p,
                        ))
                        .child(pinned_back(
                            "Back to session",
                            f32::MAX,
                            p,
                            s.closes(BackLayer::NewWorkspace),
                        )),
                    insets,
                )
                .w_full()
                .h_full(),
            ),
        s.travel(BackLayer::NewWorkspace),
    ))
}

/// Key of the surface of `modal`. Another form is another surface.
pub(crate) fn form_key(modal: &Modal) -> String {
    let kind = match modal {
        Modal::NewWorkspace { .. } => "new-workspace",
        Modal::NewAgent { .. } => "new-agent-picker",
        _ => "remote-modal",
    };
    format!("{kind}-{}", modal.form())
}

/// Key of the surface of `prompt`. Another request is another surface.
pub(crate) fn consent_key(prompt: &PromptId) -> String {
    format!("consent-{prompt:?}")
}

/// Key of the text on the surface keyed `surface` that says what it asks.
fn decision_key(surface: &str) -> String {
    format!("{surface}-decision")
}

/// Top and bottom of the window's part where `e` can be read. Dialogs lie
/// further from the system bars than their paper reaches, so it covers only what scrolls beside it
/// in [`crate::ui::under_bars`]: bars of an underlying or leaving page say nothing about `e`.
pub(crate) fn clear_of_bars(elements: &[ElementInfo], e: &ElementInfo) -> [f32; 2] {
    let [mut top, mut bottom] = [f32::MIN, f32::MAX];
    for fade in elements {
        let Some(key) = (fade.key.as_deref()).filter(|key| BAR_FADES.contains(key)) else {
            continue;
        };
        let beside = (fade.path.rsplit_once('/'))
            .and_then(|(scroller, _)| e.path.strip_prefix(scroller))
            .is_some_and(|rest| rest.starts_with('/'));
        if beside {
            let [_, y, _, height] = fade.rect;
            if key == BAR_FADES[0] {
                top = y + height;
            } else {
                bottom = y;
            }
        }
    }
    [top, bottom]
}

/// Whether the last frame of `rt` had the text of what the dialog or form on top asks in view: faded
/// in, at rest, and about a line's height of it inside whatever scrolls it. A long text may still
/// be partly out of view, or under a system bar.
pub(crate) fn decision_shown(s: &AppState, rt: &Runtime<AppState>) -> bool {
    /// Fades end at 1, but for rounding.
    const OPAQUE: f32 = 0.999;
    let surface = match (s.back_layer(), &s.model.modal) {
        (Some(BackLayer::Consent), _) => s.model.prompt_id().map(|id| consent_key(&id)),
        (Some(BackLayer::Modal | BackLayer::NewWorkspace), Some(modal)) => Some(form_key(modal)),
        _ => None,
    };
    let Some(decision) = surface.as_deref().map(decision_key) else {
        return false;
    };
    // Fading in takes many frames, and listing every element is for the last one.
    let opaque = (rt.presented(&decision)).is_some_and(|(_, opacity)| opacity >= OPAQUE);
    opaque && rt.core().find_shown(&decision).is_ok() && {
        let elements = rt.elements();
        (elements.iter()).any(|e| {
            e.key.as_ref() == Some(&decision) && in_view_between(e, clear_of_bars(&elements, e))
        })
    }
}

/// The consent dialog of the request that needs the user next.
pub fn consent(s: &AppState, p: &Palette, insets: Insets) -> Option<Dialog> {
    let prompt = s.model.prompt()?;
    let mut buttons = Vec::new();
    if prompt.busy {
        buttons.push(spinner(20.0, p));
    }
    if prompt.notice {
        buttons.push(pill(
            "consent-affirm",
            Some(&icons::CANCEL),
            &prompt.affirm,
            true,
            !prompt.busy,
            p,
            s.closes(BackLayer::Consent),
        ));
    } else {
        buttons.push(pill(
            "consent-deny",
            Some(&icons::CANCEL),
            "Deny",
            false,
            !prompt.busy,
            p,
            s.on_layer(BackLayer::Consent, |s| {
                s.act(|model| model.answer_prompt(false));
            }),
        ));
        buttons.push(pill(
            "consent-affirm",
            Some(&icons::LOCK),
            &prompt.affirm,
            true,
            !prompt.busy,
            p,
            s.on_approval(BackLayer::Consent, |s| {
                s.act(|model| model.answer_prompt(true));
            }),
        ));
    }
    let line =
        |label: &str, size, color| (!label.is_empty()).then(|| body(label.to_owned(), size, color));
    let surface = consent_key(&prompt.id);
    let decision = decision_key(&surface);
    // Without a message, the heading is all it says.
    let mut heading = section_title(prompt.heading.as_str(), p);
    let message = line(&prompt.message, 14.0, p.ink).map(|message| message.key(decision.clone()));
    if message.is_none() {
        heading = heading.key(decision);
    }
    let details = col()
        .w_full()
        .gap(12.0)
        .children(line(&prompt.context, 13.0, p.muted))
        .children((prompt.details.iter()).filter_map(|detail| line(detail, 14.0, p.ink)))
        .children(message)
        .children(
            line(&prompt.error, 13.0, p.error).map(|error| announced(error).key("consent-error")),
        );
    let content = col()
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .child(heading)
        .child(scroll_view("consent-body", f32::MAX, details, p))
        .child(
            row()
                .key("consent-actions")
                .w_full()
                .gap(8.0)
                .justify_center()
                .center_y()
                .children(buttons),
        );
    Some(modal(
        &surface,
        DialogLook {
            place: DialogPlace::Center,
            fades_with_scrim: false,
            closes_beside: false,
        },
        // The dialog itself takes focus, so a key meant for the page below answers nothing.
        content.focusable(true).no_focus_ring().autofocus(),
        p,
        insets,
        s.travel(BackLayer::Consent),
        s.closes(BackLayer::Consent),
    ))
}
