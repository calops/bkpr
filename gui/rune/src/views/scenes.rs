//! Named demo states for headless `--scene` captures, one per production page or dialog.

use crate::app::AppState;
use crate::demo;
use crate::fixtures;
use crate::model::{Downloads, HostKey, Modal, Occurrence};
use crate::notifications::Distributor;
use bkpr_mobile_core::push::{PushDestinationRow, PushHostRow, PushView};
use rune::TextEdit;

type Setup = fn(&mut AppState);

fn profile(s: &mut AppState) {
    s.act(|model| model.open_manage());
    s.model.can_save = true;
    s.model.edit_remote(None);
    s.address = TextEdit::new("tower.example.org:22");
    s.username = TextEdit::new("me");
    s.model.toggle_advanced();
}

fn session(s: &mut AppState) {
    let session = fixtures::sessions()[0].session_id.clone();
    s.act(|model| model.open_session(demo::HOST, &session, Some("workspace-rune")));
}

fn chat(s: &mut AppState) {
    session(s);
    s.act(|model| model.open_chat("workspace-rune"));
}

/// Scenes registered with Rune's snapshot runner.
pub const SCENES: &[(&str, Setup)] = &[
    ("home", |_| {}),
    ("manage", |s| s.act(|model| model.open_manage())),
    ("profile", profile),
    ("replace-profile", |s| {
        profile(s);
        s.act(|model| {
            model.modal = Some(Modal::ReplaceProfile {
                form: Occurrence::fresh(),
            });
        });
    }),
    ("settings", |s| s.act(|model| model.open_settings())),
    ("notifications", |s| {
        s.act(|model| model.open_settings());
        s.model.downloads = Some(Downloads {
            folder: "Work files".into(),
            system: true,
        });
        s.model.push.distributors = vec![Distributor {
            id: "io.heckel.ntfy".into(),
            label: "ntfy".into(),
            icon: None,
        }];
        s.model.push.pairing = Some(demo::HOST.into());
        s.model.push.view = PushView {
            supported: true,
            hosts_ready: true,
            hosts: vec![PushHostRow {
                id: demo::HOST.into(),
                label: "demo@demo.invalid:2222".into(),
                status: "Not paired on this device.".into(),
                show_devices: true,
                pairing: false,
                pair_label: "Pair",
                can_pair: true,
                destinations: vec![PushDestinationRow {
                    id: "destination".into(),
                    generation: 1,
                    label: "Tablet".into(),
                    state: "active".into(),
                    revocable: true,
                }],
            }],
            ..PushView::default()
        };
    }),
    ("consent", |s| {
        s.model.decision_notice = Some(
            "Coordinator decision unconfirmed: connection closed. Reconnect to check the current role before retrying.".into(),
        );
    }),
    ("verify", |s| {
        s.act(|model| model.open_manage());
        s.model.modal = Some(Modal::Verify {
            remote: demo::HOST.into(),
            key: HostKey {
                pin_line: fixtures::host().profile.pin_line().to_owned(),
                fingerprint: "SHA256:JjpNvkFIj7hyFLADIznbufDI2hTBbfzxMIS/PCVS7KU".into(),
            },
            form: Occurrence::fresh(),
        });
    }),
    ("password", |s| {
        s.act(|model| model.open_manage());
        s.model.modal = Some(Modal::Password {
            remote: demo::HOST.into(),
            install: false,
            form: Occurrence::fresh(),
        });
    }),
    ("workspaces", session),
    ("usage-details", |s| {
        session(s);
        s.act(|model| {
            model.open_usage(Some(0));
        });
    }),
    ("new-workspace", |s| {
        session(s);
        s.act(|model| model.open_new_workspace());
        s.workspace_name = TextEdit::new("release");
    }),
    ("pane", |s| {
        session(s);
        s.act(|model| model.open_pane("pane-shell"));
    }),
    ("chat", chat),
    ("chat-attachments", |s| {
        chat(s);
        s.chat(|chat, _| chat.toggle_attachments(2));
        s.type_draft("Looks good — shipping the glass pills.");
    }),
    ("chat-channels", |s| {
        chat(s);
        s.channels_open = true;
    }),
    ("settings-solid", |s| {
        s.model.appearance.glass = false;
        s.act(|model| model.open_settings());
    }),
    ("chat-solid", |s| {
        s.model.appearance.glass = false;
        chat(s);
        s.channels_open = true;
        s.model.toast = Some("Message sent".into());
    }),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Backend;
    use crate::model::Page;

    #[test]
    fn every_scene_reaches_its_page() {
        let expected = [
            ("home", Page::Home),
            ("manage", Page::Manage),
            ("profile", Page::Profile),
            ("settings", Page::Settings),
            ("workspaces", Page::Workspaces),
            ("pane", Page::Pane),
            ("chat", Page::Chat),
        ];
        for (name, page) in expected {
            let (_, setup) = SCENES
                .iter()
                .find(|(scene, _)| *scene == name)
                .expect("scene");
            let mut state = AppState::new(demo::model(), Backend::Demo);
            setup(&mut state);
            assert_eq!(state.model.page, page, "{name}");
        }
    }
}
