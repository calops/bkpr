//! Catalog presentation under delayed results, reconnect and real pointer input.

use super::{
    AppState, Backend, Command, PHONE, Page, SHORT, Stepper, Tx, assert_offset, back, demo,
    elements, glass, hold_back, keyed, offset, painted, scene, scroll_part_way, tap,
};
use crate::fixtures;
use crate::model::{AgentChoices, Conn, Creation, Event, Fault, Modal, Summary};
use bkpr_foreground_transport::CreationOutcome;
use bkpr_protocol::HarnessKind;
use rune::BackGestureEvent;
use std::{cell::RefCell, rc::Rc};

fn bounds<const N: usize>(stepper: &Stepper, keys: [&str; N]) -> [[f32; 4]; N] {
    let shown = elements(stepper);
    keys.map(|key| keyed(&shown, key).rect)
}

fn center_y([_, y, _, h]: [f32; 4]) -> f32 {
    y + h / 2.0
}

fn block_center(a: [f32; 4], b: [f32; 4]) -> f32 {
    (a[1].min(b[1]) + (a[1] + a[3]).max(b[1] + b[3])) / 2.0
}

fn aligned(a: f32, b: f32, surface: &str) {
    assert!(
        (a - b).abs() <= 1.0,
        "{surface}: center {a} differs from {b}"
    );
}

fn capture(stepper: &mut Stepper, name: &str) {
    super::capture_frame(stepper, "BKPR_RUNE_CATALOG_PROOF", name);
}

#[test]
fn sessions_and_manage_keep_rows_while_reconnecting() {
    let session = &fixtures::sessions()[0].session_id;
    for (name, row_key, action) in [
        ("home", format!("open-session-{session}"), "manage-sessions"),
        ("manage", format!("attach-{session}"), "connect-demo"),
    ] {
        let mut stepper = scene(name, SHORT, true, glass(true));
        stepper.runtime_mut().set_system_text_scale(2.0);
        stepper.runtime_mut().wheel(200.0, 130.0, -20.0);
        stepper.step_frames(60).expect("scroll");
        let rest = offset(&stepper, name);
        assert!(rest > 5.0);
        let anchors = [row_key.as_str(), action];
        let baseline = bounds(&stepper, anchors);
        capture(&mut stepper, &format!("{name}-before"));

        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.backend = Backend::Recorded(Vec::new());
            s.act(|m| m.set_foreground(false));
            s.act(|m| m.set_foreground(true));
        });
        stepper.step_frame().expect("reconnecting frame");
        assert_offset(&stepper, name, rest, "reconnecting");
        assert_eq!(bounds(&stepper, anchors), baseline);
        let shown = elements(&stepper);
        let badge = keyed(&shown, "offline-status");
        assert_eq!(badge.label.as_deref(), Some("Offline"));
        assert!(!badge.text_cut);
        assert_eq!(keyed(&shown, &row_key).disabled, name == "manage");
        capture(&mut stepper, &format!("{name}-offline"));

        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.backend = Backend::Demo;
            s.act(|m| m.set_foreground(false));
            s.act(|m| m.set_foreground(true));
        });
        stepper.step_frame().expect("reconnected frame");
        assert_offset(&stepper, name, rest, "reconnected");
        assert_eq!(bounds(&stepper, anchors), baseline);
        assert!(!painted(&stepper, "offline-status"));
        assert!(!keyed(&elements(&stepper), &row_key).disabled);
        capture(&mut stepper, &format!("{name}-reconnected"));
    }
}

fn hold_workspace_read(stepper: &mut Stepper) -> Vec<Command> {
    let pending = Rc::new(RefCell::new(Vec::new()));
    let held = pending.clone();
    let session = fixtures::sessions().remove(0).session_id;
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        if s.model.page != Page::Workspaces {
            tx.animated();
        }
        s.model.open_session(demo::HOST, &session, None);
        *held.borrow_mut() = s.model.take_commands();
        s.flush();
    });
    stepper.step_frame().expect("pending workspace read");
    let pending = pending.take();
    assert!(
        pending
            .iter()
            .any(|cmd| matches!(cmd, Command::OpenSession { .. }))
    );
    pending
}

fn release(stepper: &mut Stepper, held: Vec<Command>) {
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        for command in held {
            for event in demo::answer(command) {
                s.receive(event, tx);
            }
        }
    });
    stepper.step_frame().expect("workspace reply");
}

#[test]
fn a_narrow_pane_list_shows_the_model_only_on_its_managed_row() {
    let stepper = scene("workspaces", (300.0, 900.0), true, glass(false));
    let shown = elements(&stepper);
    let agent = keyed(&shown, "pane-pane-agent");
    let shell = keyed(&shown, "pane-pane-shell");
    let caption = keyed(&shown, "model");
    assert_eq!(caption.text.as_deref(), Some("Sonnet 4.6"));
    assert!(caption.path.starts_with(&format!("{}/", agent.path)));
    assert!(!shell.label.as_deref().unwrap().contains("Sonnet"));
    let [x, y, w, h] = caption.visible;
    assert!(w > 0.0 && h > 0.0 && x + w <= 300.0 && y + h <= 900.0);
}

#[test]
fn a_long_pane_model_leaves_room_for_the_branch_or_window() {
    let model = fixtures::long_model_id();
    for (width, branch, location) in [(240.0, Some("main"), "main"), (300.0, None, "agent")] {
        let mut stepper = scene("workspaces", (width, 900.0), true, glass(false));
        let held = hold_workspace_read(&mut stepper);
        let mut catalog = fixtures::catalog();
        catalog.revision += 1;
        let pane = &mut catalog.workspaces[0].panes[1];
        pane.model = Some(model.clone());
        if let Some(branch) = branch {
            pane.repository.as_mut().unwrap().branch = Some(branch.into());
        } else {
            pane.repository = None;
        }
        let generation = held
            .into_iter()
            .find_map(|command| match command {
                Command::OpenSession { generation, .. } => Some(generation),
                _ => None,
            })
            .unwrap();
        stepper.update(move |s, tx| {
            s.receive(
                Event::Catalog {
                    generation,
                    result: Ok(catalog),
                },
                tx,
            );
        });
        stepper.step_frame().expect("long model frame");

        let shown = elements(&stepper);
        let row = keyed(&shown, "pane-pane-agent");
        let subtree = format!("{}/", row.path);
        let caption = shown
            .iter()
            .find(|e| e.path.starts_with(&subtree) && e.key.as_deref() == Some("pane-location"))
            .unwrap();
        let model_caption = keyed(&shown, "model");
        assert_eq!(caption.text.as_deref(), Some(location));
        assert!(caption.visible[2] > 0.0 && !caption.text_cut, "{location}");
        assert_eq!(model_caption.text.as_deref(), Some(model.id.as_str()));
        assert!(model_caption.visible[2] > 0.0 && model_caption.text_cut);
        aligned(
            center_y(caption.rect),
            center_y(model_caption.rect),
            location,
        );
        super::capture_frame(&mut stepper, "BKPR_RUNE_MODEL_PROOF", location);
    }
}

#[test]
fn workspaces_keep_quota_and_expanded_rows_through_refresh_and_back() {
    let mut stepper = scene("workspaces", (390.0, 310.0), true, glass(true));
    let rest = scroll_part_way(&mut stepper, "workspaces");
    let chat = "chat-workspace-rune";
    let pane = "pane-pane-shell";
    let anchors = ["usage-tile-0", "expand-workspace-rune", pane, chat];
    let baseline = bounds(&stepper, anchors);
    capture(&mut stepper, "workspaces-before");

    for pass in 0..2 {
        tap(&mut stepper, "back");
        stepper.step_frames(25).expect("return Home");
        assert_eq!(stepper.state().model.page, Page::Home);
        let held = hold_workspace_read(&mut stepper);
        assert_offset(&stepper, "workspaces", rest, "first frame after reopening");
        stepper.step_by(0.06).expect("reopening animation");
        let shown = elements(&stepper);
        let page = keyed(&shown, "page-Workspaces");
        assert!(page.scale < 1.0 && page.opacity > 0.0);
        for key in anchors {
            assert_eq!(
                keyed(&shown, key).opacity,
                page.opacity,
                "{key} faded in on its own"
            );
        }
        if pass == 0 {
            capture(&mut stepper, "workspaces-reopening");
        }
        stepper.step_frames(25).expect("reopening settles");
        assert_offset(
            &stepper,
            "workspaces",
            rest,
            "awaiting an unchanged catalog",
        );
        assert_eq!(bounds(&stepper, anchors), baseline);
        if pass == 0 {
            capture(&mut stepper, "workspaces-refreshing");
            release(&mut stepper, held);
            assert_eq!(bounds(&stepper, anchors), baseline);
            tap(&mut stepper, chat);
            stepper.step_frames(20).expect("open chat");
        } else {
            tap(&mut stepper, chat);
            stepper
                .step_frames(20)
                .expect("open chat with an outstanding read");
            release(&mut stepper, held);
        }
        assert_eq!(stepper.state().model.page, Page::Chat);
        tap(&mut stepper, "back");
        stepper.step_frame().expect("first Back frame");
        assert_offset(&stepper, "workspaces", rest, "first Back frame");
        stepper.step_frames(25).expect("Back settles");
        assert_eq!(bounds(&stepper, anchors), baseline);
    }
    capture(&mut stepper, "workspaces-back");

    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|m| m.set_foreground(false)));
    stepper.step_frame().expect("offline workspace frame");
    assert_eq!(bounds(&stepper, anchors), baseline);
    assert!(painted(&stepper, "offline-status"));
    let shown = elements(&stepper);
    assert!(keyed(&shown, pane).disabled && keyed(&shown, chat).disabled);
    assert!(keyed(&shown, "new-workspace").disabled);
    assert!(!keyed(&shown, "expand-workspace-rune").disabled);
    let chat_path = format!("{}/", keyed(&shown, chat).path);
    let caption = shown
        .iter()
        .find(|item| item.path.starts_with(&chat_path) && item.text.as_deref() == Some("Open chat"))
        .expect("chat caption");
    assert_eq!(
        caption.text_color,
        Some(crate::theme::Palette::with(true, glass(true)).muted)
    );
    for key in [pane, chat, "new-workspace"] {
        tap(&mut stepper, key);
        stepper.step_frames(25).expect("offline tap");
        let model = &stepper.state().model;
        assert_eq!(model.page, Page::Workspaces);
        assert!(model.modal.is_none());
        assert!(
            model.visit().unwrap().expanded.contains("workspace-rune"),
            "tapping unavailable {key} collapsed the card"
        );
        assert_eq!(bounds(&stepper, anchors), baseline);
    }
    capture(&mut stepper, "workspaces-offline");

    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|m| m.set_foreground(true)));
    stepper.step_frame().expect("workspace restored");
    assert_eq!(bounds(&stepper, anchors), baseline);
    assert!(!keyed(&elements(&stepper), pane).disabled);
    capture(&mut stepper, "workspaces-reconnected");
}

#[test]
fn the_server_glyph_stays_with_the_session_name() {
    for name in ["home", "manage", "workspaces", "chat", "pane"] {
        for (size, scale, format) in [(PHONE, 1.0, "portrait"), ((300.0, 620.0), 2.0, "narrow")] {
            let mut stepper = scene(name, size, true, glass(true));
            stepper.runtime_mut().set_system_text_scale(scale);
            let model = &stepper.state().model;
            let session = match name {
                "chat" => model.chat.as_ref().unwrap().place.session_name.clone(),
                "pane" => model.pane.as_ref().unwrap().session_name.clone(),
                _ => fixtures::sessions().remove(0).name,
            };
            for offline in [false, true] {
                if offline {
                    stepper.update(|s: &mut AppState, _: &mut Tx| {
                        s.backend = Backend::Recorded(Vec::new());
                        s.act(|m| m.set_foreground(false));
                        s.act(|m| m.set_foreground(true));
                    });
                }
                stepper.step_frames(5).expect("identity layout");
                let shown = elements(&stepper);
                let keys = |key| {
                    shown
                        .iter()
                        .filter(move |item| !item.exiting && item.key.as_deref() == Some(key))
                };
                let (group, label) = keys("server-identity")
                    .find_map(|group| {
                        shown
                            .iter()
                            .find(|label| {
                                label.path.starts_with(&group.path)
                                    && label.text.as_deref() == Some(session.as_str())
                            })
                            .map(|label| (group, label))
                    })
                    .unwrap_or_else(|| panic!("{name} has no server identity for {session}"));
                let glyph = keys("server-icon")
                    .find(|glyph| glyph.path.starts_with(&group.path))
                    .expect("server glyph beside the session name");
                assert!(glyph.rect[0] + glyph.rect[2] <= label.rect[0], "{name}");
                assert!(glyph.visible[2] > 0.0 && label.visible[2] > 0.0, "{name}");
                aligned(center_y(glyph.rect), center_y(label.rect), name);
                if name == "chat" {
                    let workspace = &stepper
                        .state()
                        .model
                        .chat
                        .as_ref()
                        .unwrap()
                        .place
                        .workspace_name;
                    let crumb = keyed(&shown, "breadcrumb");
                    let workspace = shown
                        .iter()
                        .find(|item| {
                            item.path.starts_with(&crumb.path)
                                && item.text.as_deref() == Some(workspace.as_str())
                        })
                        .expect("workspace in breadcrumb");
                    assert!(!workspace.path.starts_with(&group.path));
                    assert!(workspace.rect[0] >= label.rect[0] + label.rect[2]);
                    let face_y = center_y(crumb.rect);
                    let back_y = center_y(keyed(&shown, "back").rect);
                    let session_y = center_y(label.rect);
                    let workspace_y = center_y(workspace.rect);
                    aligned(face_y, back_y, "Chat glass and Back");
                    aligned(session_y, face_y, "Chat session");
                    aligned(workspace_y, face_y, "Chat workspace");
                    let status = if offline { "offline" } else { "online" };
                    eprintln!(
                        "chat/{format}/{status}: pill={face_y}, back={back_y}, session={session_y}, workspace={workspace_y}"
                    );
                    capture(&mut stepper, &format!("chat-{status}-{format}"));
                }
            }
        }
    }
}

#[test]
fn sessions_heading_scrolls_with_its_settings_button() {
    for (size, scale, format) in [(PHONE, 1.0, "portrait"), ((300.0, 620.0), 2.0, "narrow")] {
        let mut stepper = scene("home", size, true, glass(true));
        stepper.runtime_mut().set_system_text_scale(scale);
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            let session = fixtures::sessions().remove(0);
            let Some(Summary::Ready { workspaces, .. }) =
                s.model.remotes[0].summaries.get_mut(&session.session_id)
            else {
                panic!("session has no workspace summary");
            };
            workspaces.extend((0..20).map(|i| (format!("test-{i}"), format!("Project {i}"), 1)));
            s.backend = Backend::Recorded(Vec::new());
        });
        stepper.step_frames(5).expect("catalog and text scale");
        let shown = elements(&stepper);
        let title = keyed(&shown, "title");
        let settings = keyed(&shown, "settings");
        assert_eq!(title.text.as_deref(), Some("Sessions"));
        assert!(!title.text_cut);
        assert!(title.rect[0] + title.rect[2] <= settings.rect[0]);
        aligned(
            center_y(title.rect),
            center_y(settings.rect),
            "Sessions title",
        );
        let footer = bounds(&stepper, ["manage-sessions"]);
        capture(&mut stepper, &format!("home-online-{format}"));

        tap(&mut stepper, "settings");
        stepper.step_frames(25).expect("open Settings");
        assert_eq!(stepper.state().model.page, Page::Settings);
        tap(&mut stepper, "back");
        stepper.step_frames(25).expect("return from Settings");
        assert_eq!(stepper.state().model.page, Page::Home);

        stepper.runtime_mut().wheel(180.0, 320.0, -180.0);
        stepper.step_frames(60).expect("scroll Sessions");
        let rest = offset(&stepper, "home");
        assert!(rest > 60.0);
        for key in ["title", "settings"] {
            assert_eq!(keyed(&elements(&stepper), key).visible[3], 0.0, "{key}");
        }
        assert_eq!(bounds(&stepper, ["manage-sessions"]), footer);
        capture(&mut stepper, &format!("home-online-{format}-scrolled"));

        tap(&mut stepper, "manage-sessions");
        stepper.step_frames(25).expect("open Manage sessions");
        assert_eq!(stepper.state().model.page, Page::Manage);
        tap(&mut stepper, "back");
        stepper
            .step_frames(25)
            .expect("return from Manage sessions");
        assert_eq!(stepper.state().model.page, Page::Home);
        assert_offset(&stepper, "home", rest, "back to scrolled Sessions");

        stepper.runtime_mut().wheel(180.0, 320.0, 180.0);
        stepper.step_frames(60).expect("scroll back to the heading");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            let session = fixtures::sessions().remove(0);
            let Some(Summary::Ready { workspaces, .. }) =
                s.model.remotes[0].summaries.get_mut(&session.session_id)
            else {
                panic!("session has no workspace summary");
            };
            workspaces.truncate(2);
            s.act(|m| m.set_foreground(false));
            s.act(|m| m.set_foreground(true));
        });
        stepper.step_frame().expect("offline layout");
        let shown = elements(&stepper);
        let status = keyed(&shown, "offline-status");
        assert!(!keyed(&shown, "title").text_cut, "{format}: title clipped");
        assert!(
            !status.text_cut && status.visible[2..] == status.rect[2..],
            "{format}: offline status clipped"
        );
        assert_eq!(bounds(&stepper, ["manage-sessions"]), footer);
        capture(&mut stepper, &format!("home-offline-{format}"));
    }
}

#[test]
fn workspace_chat_shortcut_goes_straight_to_chat_and_back_to_scrolled_sessions() {
    const OPEN: &str = "open-workspace-workspace-rune";
    const CHAT: &str = "home-chat-workspace-rune-instance-1";
    let mut stepper = scene("home", (300.0, 620.0), true, glass(true));
    stepper.runtime_mut().set_system_text_scale(2.0);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let first = fixtures::catalog().session;
        let Some(Summary::Ready { workspaces, .. }) =
            s.model.remotes[0].summaries.get_mut(&first.session_id)
        else {
            panic!("session has no workspace summary");
        };
        workspaces[0].1 = "Long workspace name ".repeat(5);
        workspaces.extend((0..12).map(|i| (format!("test-{i}"), format!("Project {i}"), 1)));
    });
    stepper.step_frames(5).expect("narrow catalog");
    capture(&mut stepper, "shortcut-home");
    stepper.runtime_mut().wheel(160.0, 145.0, -55.0);
    stepper.step_frames(60).expect("scroll Sessions");
    let rest = offset(&stepper, "home");
    assert!(rest > 10.0);
    let [open, chat] = bounds(&stepper, [OPEN, CHAT]);
    let shown = elements(&stepper);
    assert_eq!(open[0] + open[2], chat[0]);
    assert_eq!(open[1], chat[1]);
    assert_eq!(open[3], chat[3]);
    assert_eq!(keyed(&shown, CHAT).visible, chat);
    assert!(!keyed(&shown, CHAT).disabled);
    assert!(
        keyed(&shown, CHAT)
            .label
            .as_deref()
            .is_some_and(|label| label.starts_with("Open workspace chat for Long workspace name"))
    );
    capture(&mut stepper, "shortcut-sessions");

    tap(&mut stepper, CHAT);
    stepper.step_frame().expect("direct shortcut frame");
    assert_eq!(stepper.state().model.page, Page::Chat);
    assert!(stepper.state().model.visit().is_none());
    assert!(!painted(&stepper, "page-Workspaces"));
    stepper.step_frames(25).expect("chat settles");
    let shown = elements(&stepper);
    assert_eq!(
        keyed(&shown, "back").label.as_deref(),
        Some("Back to sessions")
    );
    for channel in ["channel-pill", "channels", "members"] {
        assert!(
            keyed(&shown, channel).visible[2] > 0.0,
            "{channel} is hidden"
        );
    }
    capture(&mut stepper, "shortcut-chat");

    let shown = hold_back(&mut stepper, 0.6);
    assert!(!keyed(&shown, "page-Home").exiting);
    assert!(!painted(&stepper, "page-Workspaces"));
    capture(&mut stepper, "shortcut-back-preview");
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(25).expect("cancelled Back settles");
    assert_eq!(stepper.state().model.page, Page::Chat);

    stepper.update(|s: &mut AppState, _: &mut Tx| {
        // Hold the summary refresh so it can't replace the long, scrolled fixture list.
        s.backend = Backend::Recorded(Vec::new());
    });
    stepper.step_frame().expect("hold refresh");
    tap(&mut stepper, "back");
    stepper.step_frames(25).expect("return to Sessions");
    assert_eq!(stepper.state().model.page, Page::Home);
    assert_offset(&stepper, "home", rest, "back from shortcut");
    assert_eq!(bounds(&stepper, [OPEN, CHAT]), [open, chat]);
    eprintln!(
        "shortcut Sessions scroll: {rest:.1} before Chat, {:.1} after Back",
        offset(&stepper, "home")
    );
    capture(&mut stepper, "shortcut-back");

    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|m| m.set_foreground(false)));
    stepper.step_frame().expect("offline Sessions");
    assert_eq!(bounds(&stepper, [OPEN, CHAT]), [open, chat]);
    assert!(keyed(&elements(&stepper), CHAT).disabled);
    tap(&mut stepper, CHAT);
    stepper.step_frame().expect("tap unavailable Chat");
    assert_eq!(stepper.state().model.page, Page::Home);
    capture(&mut stepper, "shortcut-offline");

    tap(&mut stepper, OPEN);
    stepper.step_frame().expect("ordinary workspace row");
    let model = &stepper.state().model;
    assert_eq!(model.page, Page::Workspaces);
    assert!(model.visit().unwrap().expanded.contains("workspace-rune"));
}

#[test]
fn offline_status_floats_over_scrolling_rows_and_away_from_back() {
    for (name, route) in [("manage", Page::Manage), ("workspaces", Page::Workspaces)] {
        for (size, scale, format) in [(PHONE, 1.0, "portrait"), ((300.0, 620.0), 2.0, "narrow")] {
            let mut stepper = scene(name, size, true, glass(true));
            stepper.runtime_mut().set_system_text_scale(scale);
            if route == Page::Workspaces {
                stepper.update(|s: &mut AppState, _: &mut Tx| {
                    let catalog = s.model.visits[0].catalog.as_mut().unwrap();
                    let template = catalog.workspaces[1].clone();
                    for project in [
                        "Research",
                        "Operations",
                        "Releases",
                        "Sandbox",
                        "Notes",
                        "Examples",
                        "Tests",
                        "Prototype",
                    ] {
                        let mut workspace = template.clone();
                        workspace.workspace_id = format!("fixture-{project}");
                        workspace.workspace_name = project.to_owned();
                        catalog.workspaces.push(workspace);
                    }
                });
            }
            stepper.step_frames(5).expect("catalog and text scale");
            let fixed = ["breadcrumb", "back", name];
            let connected = bounds(&stepper, fixed);
            let pill_y = center_y(connected[0]);
            let button_y = center_y(connected[1]);
            aligned(pill_y, button_y, name);
            let title = bounds(&stepper, ["title"])[0];
            let centered_title = if route == Page::Workspaces {
                block_center(title, bounds(&stepper, ["identity-context"])[0])
            } else {
                center_y(title)
            };
            aligned(centered_title, pill_y, name);
            eprintln!(
                "{name}/{format}/online: pill={pill_y}, button={button_y}, content={centered_title}"
            );
            capture(&mut stepper, &format!("{name}-online-{format}"));
            if route == Page::Workspaces {
                stepper.runtime_mut().wheel(180.0, 320.0, -180.0);
                stepper.step_frames(60).expect("scroll while connected");
                assert!(offset(&stepper, name) > 40.0);
                assert_eq!(bounds(&stepper, fixed), connected);
                capture(&mut stepper, &format!("{name}-online-{format}-scrolled"));
                stepper.runtime_mut().wheel(180.0, 320.0, 180.0);
                stepper.step_frames(60).expect("return to the top");
                assert_offset(&stepper, name, 0.0, "back at the top");
            }
            let host = (route == Page::Workspaces).then(|| bounds(&stepper, ["catalog-host"]));
            stepper.update(|s: &mut AppState, _: &mut Tx| {
                s.backend = Backend::Recorded(Vec::new());
                s.act(|m| m.set_foreground(false));
                s.act(|m| m.set_foreground(true));
            });
            stepper.step_frame().expect("offline layout");
            assert_eq!(bounds(&stepper, fixed), connected);
            let shown = elements(&stepper);
            let status = keyed(&shown, "offline-status");
            let [x, y, w, h] = status.rect;
            let pill = keyed(&shown, "breadcrumb");
            let [left, top, width, height] = pill.rect;
            let offline_title = keyed(&shown, "title");
            assert!(!offline_title.text_cut, "{name} at {format}");
            assert_eq!(status.text.as_deref(), Some("Offline"));
            assert!(!status.text_cut && status.visible[2] == w && status.visible[3] == h);
            let centered_title = if route == Page::Workspaces {
                assert_eq!(offline_title.rect, title);
                let context = keyed(&shown, "identity-context").rect;
                aligned(center_y(status.rect), center_y(context), "Workspace status");
                block_center(offline_title.rect, context)
            } else {
                let title_y = center_y(offline_title.rect);
                if (title_y - center_y(status.rect)).abs() <= 1.0 {
                    aligned(title_y, pill_y, name);
                } else {
                    assert!(y >= offline_title.rect[1] + offline_title.rect[3] - 0.1);
                }
                block_center(offline_title.rect, status.rect)
            };
            aligned(centered_title, pill_y, name);
            eprintln!(
                "{name}/{format}/offline: pill={pill_y}, button={button_y}, content={centered_title}"
            );
            assert!(x >= left && x + w <= left + width && y >= top && y + h <= top + height);
            assert!(keyed(&shown, name).rect[1] < top);
            assert!(status.path.starts_with(&pill.path));
            assert_eq!(
                status.text_color,
                Some(crate::theme::Palette::with(true, glass(true)).error)
            );
            if let Some(host) = host {
                let host_rect = keyed(&shown, "catalog-host").rect;
                assert_eq!([host_rect], host);
                let [host_left, _, host_width, _] = host_rect;
                assert!(x >= host_left + host_width);
            }
            capture(&mut stepper, &format!("{name}-offline-{format}"));
            if route == Page::Workspaces {
                stepper.runtime_mut().wheel(180.0, 320.0, -180.0);
                stepper.step_frames(60).expect("scroll under the heading");
                assert!(offset(&stepper, name) > 40.0);
                assert_eq!(bounds(&stepper, fixed), connected);
                assert_eq!(bounds(&stepper, ["offline-status"]), [status.rect]);
                let scrolled = elements(&stepper);
                let first = keyed(&scrolled, "workspace-workspace-rune");
                assert!(first.rect[1] < top + height && first.visible[3] > 0.0);
                capture(&mut stepper, &format!("{name}-offline-{format}-scrolled"));
            }
            tap(&mut stepper, "offline-status");
            stepper.step_frame().expect("tap the status");
            assert_eq!(stepper.state().model.page, route);
            if route == Page::Workspaces {
                assert!(
                    stepper
                        .state()
                        .model
                        .visit()
                        .unwrap()
                        .expanded
                        .contains("workspace-rune")
                );
            }
            tap(&mut stepper, "back");
            stepper.step_frame().expect("adjacent Back");
            assert_eq!(stepper.state().model.page, Page::Home);
        }
    }
}

#[test]
fn manage_distinguishes_one_offline_host_from_an_online_host() {
    let mut stepper = scene("manage", PHONE, false, glass(false));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let mut offline = s.model.remotes[0].clone();
        offline.host.id = "offline-demo".to_owned();
        offline.conn = Conn::Off;
        s.model.remotes.push(offline);
    });
    stepper.step_frame().expect("one remote with a cache");
    let shown = elements(&stepper);
    assert_eq!(
        keyed(&shown, "offline-status").text.as_deref(),
        Some("1 offline")
    );
    assert_eq!(
        keyed(&shown, "status-demo").text.as_deref(),
        Some("Connected")
    );
    assert_eq!(
        keyed(&shown, "status-offline-demo").text.as_deref(),
        Some("Offline")
    );
}

#[test]
fn creation_status_and_its_diagnostic_leave_the_action_row_clear() {
    let mut stepper = scene("workspaces", PHONE, false, glass(false));
    let fixed = ["page-header", "expand-workspace-rune", "new-workspace"];
    let connected = bounds(&stepper, fixed);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.visits[0].creation = Creation::Creating;
    });
    stepper.step_frame().expect("pending creation");
    assert_eq!(bounds(&stepper, fixed), connected);
    let shown = elements(&stepper);
    let status = keyed(&shown, "creation-status");
    assert!(status.path.starts_with(&keyed(&shown, "page-header").path));
    assert_eq!(status.text.as_deref(), Some("Creating…"));

    let diagnostic = "The remote refused the shell. Check the workspace permissions.";
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.model.visits[0].creation = Creation::Failed(diagnostic.to_owned());
    });
    stepper.step_frame().expect("failed creation");
    assert_eq!(bounds(&stepper, fixed), connected);
    let shown = elements(&stepper);
    assert_eq!(
        keyed(&shown, "creation-status").text.as_deref(),
        Some("Creation failed")
    );
    assert_eq!(
        keyed(&shown, "creation-error").text.as_deref(),
        Some(diagnostic)
    );
}

const NEW_AGENT: &str = "new-agent-workspace-rune";
const NEW_SHELL: &str = "new-shell-workspace-rune";
const HARNESS_STATUS: &str = "managed-harness-status";

fn agent_picker(stepper: &mut Stepper) -> u64 {
    tap(stepper, NEW_AGENT);
    stepper.step_frames(30).expect("open picker");
    let Some(Modal::NewAgent { picker, .. }) = &stepper.state().model.modal else {
        panic!("no managed agent picker");
    };
    let AgentChoices::Loading(read) = &picker.choices else {
        panic!("picker should wait for the host");
    };
    read.generation
}

fn show_agent_choices(
    stepper: &mut Stepper,
    generation: u64,
    result: Result<Vec<HarnessKind>, Fault>,
) {
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::ManagedHarnesses { generation, result });
    });
    stepper.step_frames(30).expect("show picker result");
}

#[test]
fn managed_agent_picker_distinguishes_loading_empty_and_older_host() {
    let mut stepper = scene("workspaces", PHONE, false, glass(false));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.backend = Backend::Recorded(Vec::new());
    });
    stepper.step_frame().expect("recorded backend");
    for (result, message) in [
        (
            Ok(Vec::new()),
            "No managed harnesses are available to this client.",
        ),
        (
            Err(Fault::other("Update Bkpr on this host to start agents")),
            "Update Bkpr on this host to start agents",
        ),
    ] {
        let generation = agent_picker(&mut stepper);
        let shown = elements(&stepper);
        assert_eq!(
            keyed(&shown, HARNESS_STATUS).text.as_deref(),
            Some("Checking the host for managed harnesses…")
        );
        assert!(keyed(&shown, "close-agent-picker").focused);
        assert!(!keyed(&shown, NEW_AGENT).focused);
        show_agent_choices(&mut stepper, generation, result);
        assert_eq!(
            keyed(&elements(&stepper), HARNESS_STATUS).text.as_deref(),
            Some(message)
        );
        assert!(!painted(&stepper, "start-agent-claude"));
        hold_back(&mut stepper, 0.6);
        back(&mut stepper, BackGestureEvent::Committed);
        stepper.step_frames(30).expect("Back to workspace");
        assert_eq!(stepper.state().model.page, Page::Workspaces);
        assert!(stepper.state().model.modal.is_none());
    }
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.act(|model| model.set_foreground(false));
        s.act(|model| model.set_foreground(true));
        s.backend = Backend::Recorded(Vec::new());
    });
    stepper.step_frames(30).expect("retained offline catalog");
    tap(&mut stepper, NEW_AGENT);
    stepper
        .step_frames(30)
        .expect("press unavailable agent picker");
    assert!(stepper.state().model.modal.is_none());
    let Backend::Recorded(commands) = &stepper.state().backend else {
        panic!("expected recorded commands");
    };
    assert!(
        !commands
            .iter()
            .any(|command| command == "list managed harnesses")
    );
}

#[test]
fn managed_agent_actions_fit_narrow_scaled_text_and_dispatch_the_selected_harness() {
    let mut stepper = scene("workspaces", (280.0, PHONE.1), false, glass(false));
    stepper.runtime_mut().set_system_text_scale(2.0);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.visits[0].usage = Default::default();
        s.backend = Backend::Recorded(Vec::new());
    });
    stepper.step_frames(30).expect("narrow scaled workspace");
    let shown = elements(&stepper);
    let agent = keyed(&shown, NEW_AGENT);
    let shell = keyed(&shown, NEW_SHELL);
    let [x, y, w, h] = agent.rect;
    assert!(x > 0.0 && x + w < 280.0 && h >= 44.0);
    assert!(y >= shell.rect[1] + shell.rect[3]);
    for (button, label) in [(shell, "New shell"), (agent, "New agent")] {
        assert!(shown.iter().any(|child| {
            child.path.starts_with(&button.path)
                && child.text.as_deref() == Some(label)
                && !child.text_cut
        }));
    }
    let generation = agent_picker(&mut stepper);
    show_agent_choices(
        &mut stepper,
        generation,
        Ok(vec![HarnessKind::Claude, HarnessKind::Opencode]),
    );
    let shown = elements(&stepper);
    let choice = keyed(&shown, "start-agent-opencode");
    assert_eq!(choice.label.as_deref(), Some("Start OpenCode"));
    assert!(choice.visible[2] >= choice.rect[2] - 1.0 && choice.visible[3] >= 44.0);
    assert!(!painted(&stepper, "start-agent-codex"));
    tap(&mut stepper, "start-agent-opencode");
    stepper.step_frames(30).expect("selected harness pending");
    assert_eq!(
        keyed(&elements(&stepper), HARNESS_STATUS).text.as_deref(),
        Some("Starting agent…")
    );
    assert!(!painted(&stepper, "start-agent-opencode"));
    let Backend::Recorded(commands) = &stepper.state().backend else {
        panic!("expected recorded commands");
    };
    assert_eq!(
        commands
            .iter()
            .map(String::as_str)
            .filter(|command| command.starts_with("create "))
            .collect::<Vec<_>>(),
        ["create opencode in workspace-rune"]
    );
}

#[test]
fn managed_agent_receipt_waits_for_predictive_back_to_commit_or_cancel() {
    for cancel in [false, true] {
        let mut stepper = scene("workspaces", PHONE, false, glass(false));
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.backend = Backend::Recorded(Vec::new());
        });
        stepper.step_frame().expect("recorded backend");
        let list = agent_picker(&mut stepper);
        show_agent_choices(&mut stepper, list, Ok(vec![HarnessKind::Claude]));

        let launch = Rc::new(RefCell::new(None));
        let out = launch.clone();
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.model.start_agent(HarnessKind::Claude);
            let commands = s.model.take_commands();
            let [Command::CreateAgent { generation, .. }] = commands.as_slice() else {
                panic!("expected one launch");
            };
            *out.borrow_mut() = Some(*generation);
        });
        stepper.step_frames(30).expect("launch pending");
        let generation = launch.borrow().expect("launch generation");
        let mut catalog = fixtures::catalog();
        catalog.revision += 1;
        let mut pane = catalog.workspaces[0].panes[1].clone();
        pane.pane_id = "pane-new-claude".into();
        catalog.workspaces[0].panes.push(pane);
        hold_back(&mut stepper, 0.6);
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            s.receive(
                Event::Created {
                    generation,
                    outcome: CreationOutcome::Accepted {
                        catalog,
                        pane_id: "pane-new-claude".into(),
                    },
                },
                tx,
            );
        });
        stepper
            .step_frames(30)
            .expect("accepted receipt while Back is held");
        assert_eq!(stepper.state().model.page, Page::Workspaces);
        assert_eq!(
            keyed(&elements(&stepper), HARNESS_STATUS).text.as_deref(),
            Some("Agent started.")
        );
        let Backend::Recorded(commands) = &stepper.state().backend else {
            panic!("expected recorded commands");
        };
        assert!(
            !commands
                .iter()
                .any(|command| command.starts_with("watch pane "))
        );

        back(
            &mut stepper,
            if cancel {
                BackGestureEvent::Cancelled
            } else {
                BackGestureEvent::Committed
            },
        );
        stepper.step_frames(30).expect("resolve Back");
        let state = stepper.state();
        assert!(state.model.modal.is_none());
        let Backend::Recorded(commands) = &state.backend else {
            panic!("expected recorded commands");
        };
        if cancel {
            assert_eq!(state.model.page, Page::Pane);
            assert_eq!(
                state.model.pane.as_ref().unwrap().pane_id,
                "pane-new-claude"
            );
            assert!(
                commands
                    .iter()
                    .any(|command| command == "watch pane pane-new-claude")
            );
        } else {
            assert_eq!(state.model.page, Page::Workspaces);
            assert!(state.model.pane.is_none());
            assert!(
                !commands
                    .iter()
                    .any(|command| command.starts_with("watch pane "))
            );
        }
    }
}

#[test]
fn cold_workspace_read_shows_loading_not_cached_actions() {
    let mut stepper = scene("home", PHONE, false, glass(false));
    let held = hold_workspace_read(&mut stepper);
    stepper.step_frames(25).expect("cold route settles");
    let shown = elements(&stepper);
    assert_eq!(
        keyed(&shown, "workspaces-message").text.as_deref(),
        Some("Loading workspaces…")
    );
    let header = ["breadcrumb", "title", "back", "catalog-host"];
    let loading = bounds(&stepper, header);
    assert_eq!(
        keyed(&shown, "catalog-host").text.as_deref(),
        Some("demo.invalid")
    );
    assert!(!painted(&stepper, "new-workspace"));
    capture(&mut stepper, "workspaces-cold");
    release(&mut stepper, held);
    assert_eq!(bounds(&stepper, header), loading);
    assert!(painted(&stepper, "new-workspace"));
    assert!(painted(&stepper, "expand-workspace-rune"));
    assert!(!painted(&stepper, "workspaces-message"));
}

#[test]
fn completed_list_refusal_keeps_retry_and_diagnostics_without_moving_rows() {
    let mut stepper = scene("manage", PHONE, false, glass(false));
    let row = format!("attach-{}", fixtures::sessions()[0].session_id);
    let baseline = bounds(&stepper, [row.as_str()]);
    let error = "Session list refused by the remote.\n".repeat(25);
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.backend = Backend::Recorded(Vec::new());
        s.model
            .remote_mut(demo::HOST)
            .unwrap()
            .session_refresh_error = Some(error);
    });
    stepper.step_frame().expect("refused list");
    assert_eq!(bounds(&stepper, [row.as_str()]), baseline);
    let shown = elements(&stepper);
    assert!(!keyed(&shown, "status-demo").text_cut);
    assert!(
        keyed(&shown, "message")
            .text
            .as_deref()
            .unwrap()
            .contains("Session list refused")
    );
    assert!(keyed(&shown, "retry-demo").rect[1] < keyed(&shown, "message").rect[1]);
    assert!(keyed(&shown, &row).disabled);
    capture(&mut stepper, "manage-list-refused");
    tap(&mut stepper, "retry-demo");
    stepper.step_frame().expect("retry in flight");
    assert_eq!(bounds(&stepper, [row.as_str()]), baseline);
    assert!(keyed(&elements(&stepper), "retry-demo").disabled);

    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model
            .remote_mut(demo::HOST)
            .unwrap()
            .replace_sessions(fixtures::sessions());
    });
    stepper.step_frame().expect("same list on Retry");
    assert_eq!(bounds(&stepper, [row.as_str()]), baseline);
    assert!(!painted(&stepper, "retry-demo"));
    assert!(!keyed(&elements(&stepper), &row).disabled);
}
