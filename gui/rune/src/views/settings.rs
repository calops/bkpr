//! Settings: glass appearance, the download folder and per-host
//! notifications.

use super::{Insets, pinned_back, scene};
use crate::app::{AppState, ScrollPlace};
use crate::appearance::{self, GlassBlur, GlassPreference, RANGES, TINT_CAP};
use crate::back::BackLayer;
use crate::icons;
use crate::model::{Downloads, Page};
use crate::notifications::Revoking;
use crate::theme::{self, Palette};
use crate::ui::{
    SliderEdit, advanced_disclosure, announced, body, card_reveal, form_field, host_label,
    icon_pill, page_header, panel, picture_pill, pill, sans, section_title, server_name, slider,
    spinner, toggle,
};
use bkpr_mobile_core::push::{PushDestinationRow, PushHostRow};
use rune::{El, TextEdit, col, row, text};

/// The Settings page.
pub fn settings(s: &AppState, p: &Palette, insets: Insets) -> El {
    let mut children = vec![
        page_header("Settings", true, p),
        section_title("Appearance", p),
        appearance_panel(s, p),
    ];
    #[cfg(all(target_os = "android", feature = "preview-fps"))]
    children.push(
        panel(p).key("preview").padding(4.0).child(
            toggle(
                "fps-counter",
                "FPS counter",
                text("FPS counter")
                    .font(sans(15.0, 600.0))
                    .color(p.ink)
                    .grow(1.0),
                s.fps.enabled(),
                true,
                p,
                |s: &mut AppState| s.fps.toggle(),
            )
            .w_full()
            .h(48.0)
            .pl(12.0),
        ),
    );
    children.extend(
        s.model
            .downloads
            .as_ref()
            .map(|downloads| downloads_panel(downloads, p)),
    );
    notifications(s, p, &mut children);
    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(scene(
            "settings",
            ScrollPlace::Page(Page::Settings),
            insets,
            [theme::BACK_INSET, insets.gutter],
            children,
            p,
        ))
        .child(pinned_back(
            "Back to sessions",
            super::COLUMN,
            p,
            s.closes(BackLayer::Page),
        ))
}

fn downloads_panel(downloads: &Downloads, p: &Palette) -> El {
    let folder = match (downloads.folder.as_str(), downloads.system) {
        ("", true) => "Downloads",
        ("", false) => "Choose where to save attachments.",
        (folder, _) => folder,
    };
    let reset = (downloads.system && !downloads.folder.is_empty()).then(|| {
        pill(
            "system-downloads",
            Some(&icons::RETRY),
            "Use Downloads",
            false,
            true,
            p,
            |s: &mut AppState| s.act(|model| model.configure_downloads(true)),
        )
    });
    panel(p)
        .key("downloads")
        .padding(10.0)
        .gap(8.0)
        .child(section_title("Download folder", p))
        .child(announced(body(folder, 14.0, p.secondary)))
        .child(
            pills()
                .justify_center()
                .child(pill(
                    "choose-folder",
                    Some(&icons::EDIT),
                    "Choose folder",
                    false,
                    true,
                    p,
                    |s: &mut AppState| s.act(|model| model.configure_downloads(false)),
                ))
                .children(reset),
        )
}

/// A row of pills that wraps when they do not fit, which large text makes likely.
fn pills() -> El {
    row().w_full().gap(7.0).flex_wrap()
}

fn notifications(s: &AppState, p: &Palette, children: &mut Vec<El>) {
    let push = &s.model.push;
    let view = &push.view;
    children.push(section_title("Notifications", p));
    children.push(body(
        if view.supported {
            "Opt in for each SSH host. Android receives encrypted session and status alerts through your UnifiedPush distributor without leaving an SSH connection open."
        } else {
            "Push notifications are available in the Android app."
        },
        14.0,
        p.secondary,
    ));
    if !view.status.is_empty() {
        children.push(announced(body(view.status, 14.0, p.ink)).key("push-status"));
    }
    if !view.supported {
        return;
    }
    if view.hosts_ready && push.distributors.is_empty() {
        children.push(pills().child(pill(
            "distributor-listing",
            None,
            "View ntfy on Google Play",
            false,
            true,
            p,
            |s: &mut AppState| s.act(|model| model.open_distributor_listing()),
        )));
    }
    if view.permission_needed {
        children.push(pills().child(pill(
            "allow-notifications",
            None,
            "Allow notifications",
            false,
            !view.busy,
            p,
            |s: &mut AppState| s.act(|model| model.allow_notifications()),
        )));
    }
    if view.hosts_ready && view.hosts.is_empty() {
        children.push(body(
            "Add a saved SSH host and authorize this device key in Manage sessions first.",
            14.0,
            p.secondary,
        ));
    }
    children.extend(view.hosts.iter().map(|host| host_panel(s, host, p)));
}

fn host_panel(s: &AppState, host: &PushHostRow, p: &Palette) -> El {
    let idle = !s.model.push.view.busy;
    let mut card = panel(p)
        .key(format!("push-{}", host.id))
        .padding(10.0)
        .gap(8.0)
        .child(server_name(
            host_label(host.label.clone(), false, p),
            false,
            p,
        ));
    if !host.status.is_empty() {
        card = card.child(
            row()
                .w_full()
                .gap(7.0)
                .center_y()
                .children(host.pairing.then(|| spinner(18.0, p)))
                .child(
                    announced(body(host.status.clone(), 13.0, p.secondary))
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    let pair = (host.can_pair || host.pairing).then(|| {
        let id = host.id.clone();
        let caption = if host.can_pair {
            host.pair_label
        } else {
            "Pairing…"
        };
        pill(
            &format!("pair-{}", host.id),
            Some(&icons::ADD),
            caption,
            true,
            host.can_pair && idle,
            p,
            move |s: &mut AppState| {
                s.networks = TextEdit::new("");
                s.act(|model| model.toggle_pairing(&id));
            },
        )
        .label(format!("{caption} on {}", host.label))
    });
    let id = host.id.clone();
    let devices = pill(
        &format!("devices-{}", host.id),
        Some(&icons::DEVICES),
        "View paired devices",
        false,
        idle,
        p,
        move |s: &mut AppState| s.act(|model| model.list_devices(&id)),
    )
    .label(format!("View paired devices on {}", host.label));
    card = card
        .child(pills().justify_center().children(pair).child(devices))
        .child(card_reveal(
            &format!("pairing-{}", host.id),
            s.model.push.pairing.as_deref() == Some(host.id.as_str()),
            distributors(s, host, p),
        ));
    if host.show_devices {
        card = card.child(section_title("Paired devices", p));
        if host.destinations.is_empty() {
            card = card.child(body("No paired devices.", 13.0, p.secondary));
        }
    }
    card.children(
        host.destinations
            .iter()
            .map(|device| paired_device(s, host, device, p)),
    )
}

/// The installed distributors a host may be paired through, with the advanced options.
fn distributors(s: &AppState, host: &PushHostRow, p: &Palette) -> El {
    let push = &s.model.push;
    let idle = !push.view.busy;
    let choices = push.distributors.iter().map(|distributor| {
        let (host_id, id) = (host.id.clone(), distributor.id.clone());
        picture_pill(
            &format!("distributor-{}-{}", host.id, distributor.id),
            distributor.icon.as_ref(),
            &format!("Pair with {}", distributor.label),
            host.can_pair && idle,
            p,
            move |s: &mut AppState| {
                let networks = if s.model.push.advanced {
                    s.networks.text.to_string()
                } else {
                    String::new()
                };
                s.act(|model| model.pair(&host_id, &id, &networks));
            },
        )
        .w_full()
    });
    let options = col()
        .w_full()
        .gap(7.0)
        .child(form_field(
            &s.networks,
            &format!("networks-{}", host.id),
            "Trusted private push server IP range (CIDR)",
            push.advanced && idle,
            p,
            |s: &mut AppState| &mut s.networks,
            |_, _| {},
        ))
        .child(body(
            "Only for a self-hosted push server on a private network. For example, 192.168.1.42/32 allows that one IP. Leave blank for ntfy.sh.",
            13.0,
            p.secondary,
        ));
    col()
        .w_full()
        .gap(7.0)
        .child(section_title("Installed distributors", p))
        .children(choices)
        .child(
            col()
                .w_full()
                .child(advanced_disclosure(
                    &format!("pairing-advanced-{}", host.id),
                    push.advanced,
                    true,
                    p,
                    |s: &mut AppState| s.act(|model| model.toggle_pairing_options()),
                ))
                .child(card_reveal(
                    &format!("pairing-options-{}", host.id),
                    push.advanced,
                    options,
                )),
        )
}

fn paired_device(s: &AppState, host: &PushHostRow, device: &PushDestinationRow, p: &Palette) -> El {
    let push = &s.model.push;
    let subject = Revoking {
        host: host.id.clone(),
        destination: device.id.clone(),
        generation: device.generation,
    };
    let confirming = push.revoking.as_ref() == Some(&subject);
    let key = format!("{}-{}-{}", host.id, device.id, device.generation);
    let revoke = device.revocable.then(|| {
        icon_pill(
            &format!("revoke-{key}"),
            &icons::CANCEL,
            &format!("Revoke {} generation {}", device.label, device.generation),
            !push.view.busy,
            p,
            move |s: &mut AppState| {
                let subject = subject.clone();
                s.act(|model| model.confirm_revoke(Some(subject)));
            },
        )
    });
    let confirmation = col()
        .w_full()
        .gap(4.0)
        .child(body(
            "Stop future alerts to this destination? Already dispatched notifications cannot be recalled.",
            13.0,
            p.secondary,
        ))
        .child(
            pills()
                .child(pill(
                    &format!("revoke-cancel-{key}"),
                    None,
                    "Cancel",
                    false,
                    confirming,
                    p,
                    |s: &mut AppState| s.act(|model| model.confirm_revoke(None)),
                ))
                .child(pill(
                    &format!("revoke-confirm-{key}"),
                    None,
                    "Confirm revoke",
                    false,
                    confirming && !push.view.busy,
                    p,
                    |s: &mut AppState| s.act(|model| model.revoke()),
                )),
        );
    col()
        .key(format!("device-{key}"))
        .w_full()
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    body(format!("{} · {}", device.label, device.state), 13.0, p.ink)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .children(revoke),
        )
        .child(card_reveal(
            &format!("revoking-{key}"),
            confirming,
            confirmation,
        ))
}

/// Change one appearance field; `store` persists it.
fn tune(s: &mut AppState, store: bool, change: impl FnOnce(&mut GlassPreference)) {
    let mut appearance = s.model.appearance;
    change(&mut appearance);
    s.act(|model| model.set_appearance(appearance, store));
}

/// Apply a slider gesture to the field `set` writes, storing it when the gesture ends.
fn tune_by(s: &mut AppState, edit: SliderEdit, set: fn(&mut GlassPreference, f32)) {
    let (value, store) = match edit {
        SliderEdit::Moved(value) => (value, false),
        SliderEdit::Committed(value) => (value, true),
    };
    tune(s, store, |appearance| set(appearance, value));
}

/// The glass switch and its blur and tint tunables.
fn appearance_panel(s: &AppState, p: &Palette) -> El {
    let current = s.model.appearance;
    let on = current.glass;
    let note = |label: String, color| body(label, 13.0, color).px(8.0);
    if p.blur == GlassBlur::Unavailable {
        return panel(p).key("appearance").padding(4.0).child(
            note(
                "Glass effects need Android 17 or later and graphics that can draw them. Without \
                 that, floating controls, dialogs and notices are solid."
                    .into(),
                p.secondary,
            )
            .py(8.0),
        );
    }
    panel(p)
        .key("appearance")
        .padding(4.0)
        .gap(2.0)
        .child(
            toggle(
                "glass-effects",
                "Glass effects",
                text("Glass effects")
                    .font(sans(15.0, 600.0))
                    .color(p.ink)
                    .grow(1.0),
                on,
                true,
                p,
                |s: &mut AppState| tune(s, true, |a| a.glass = !a.glass),
            )
            .w_full()
            .h(48.0)
            .pl(12.0),
        )
        .child(announced(note(
            if on && p.blur == GlassBlur::Paused {
                "Android has blur turned off for now, for example to save power. Until it is back, floating controls, dialogs and notices are solid."
            } else if on {
                "Floating controls blur what is behind them; dialogs and notices let it show through."
            } else {
                "Floating controls, dialogs and notices are solid, without blur or transparency."
            }
            .into(),
            p.secondary,
        )))
        .child(slider(
            "glass-blur",
            "Blur radius",
            current.blur,
            RANGES.blur,
            format!("{} px", current.blur),
            on,
            p,
            |s: &mut AppState, edit| tune_by(s, edit, |a, value| a.blur = value),
        ))
        .child(slider(
            "glass-tint",
            "Tint opacity",
            current.tint_percent,
            RANGES.tint_percent,
            format!("{:.0}%", current.tint_percent),
            on,
            p,
            |s: &mut AppState, edit| tune_by(s, edit, |a, value| a.tint_percent = value),
        ))
        .child(note(
            if on {
                format!(
                    "Relative to the default tint. Effective opacity {:.0}%, at most {:.0}%.",
                    p.glass_tint() * 100.0,
                    TINT_CAP * 100.0
                )
            } else {
                "Relative to the default tint. Kept while glass is off.".into()
            },
            if on { p.secondary } else { p.muted },
        ))
        .children((!s.model.appearance_status.is_empty()).then(|| {
            announced(note(s.model.appearance_status.clone(), p.error).key("appearance-error"))
        }))
        .child(row().w_full().padding(4.0).child(pill(
            "reset-glass",
            Some(&icons::RETRY),
            "Reset glass",
            false,
            true,
            p,
            |s: &mut AppState| tune(s, true, |a| *a = appearance::defaults()),
        )))
}
