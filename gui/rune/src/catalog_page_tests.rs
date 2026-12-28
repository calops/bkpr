//! Catalog presentation under delayed results, reconnect and real pointer input.

use super::{
    AppState, Backend, Command, PHONE, Page, SHORT, Stepper, Tx, assert_offset, demo, elements,
    glass, keyed, offset, painted, scene, scroll_part_way, tap,
};
use crate::fixtures;
use std::{cell::RefCell, path::PathBuf, rc::Rc};

fn bounds<const N: usize>(stepper: &Stepper, keys: [&str; N]) -> [[f32; 4]; N] {
    let shown = elements(stepper);
    keys.map(|key| keyed(&shown, key).rect)
}

fn capture(stepper: &mut Stepper, name: &str) {
    if let Some(directory) = std::env::var_os("BKPR_RUNE_CATALOG_PROOF") {
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("catalog proof directory");
        let (frame, _) = stepper.step_and_read_rgba().expect("catalog frame");
        rune::render::write_png(
            &directory.join(format!("{name}.png")),
            frame.width,
            frame.height,
            &frame.bytes,
        )
        .expect("catalog capture");
    }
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
        let caption_path = format!("{}/", badge.path);
        assert_eq!(badge.label.as_deref(), Some("Offline"));
        assert!(shown.iter().any(|item| {
            item.path.starts_with(&caption_path)
                && item.text.as_deref() == Some("Offline")
                && !item.text_cut
        }));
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
fn cold_workspace_read_shows_loading_not_cached_actions() {
    let mut stepper = scene("home", PHONE, false, glass(false));
    let held = hold_workspace_read(&mut stepper);
    stepper.step_frames(25).expect("cold route settles");
    let shown = elements(&stepper);
    assert_eq!(
        keyed(&shown, "workspaces-message").text.as_deref(),
        Some("Loading workspaces…")
    );
    assert!(!painted(&stepper, "new-workspace"));
    capture(&mut stepper, "workspaces-cold");
    release(&mut stepper, held);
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
