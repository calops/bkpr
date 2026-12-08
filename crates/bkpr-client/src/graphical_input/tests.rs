use super::*;
use std::{
    sync::mpsc::{Receiver, channel},
    thread,
    time::Duration,
};

const GEOMETRY: DisplayGeometry = DisplayGeometry {
    revision: 3,
    width: 640,
    height: 480,
};

fn fixture() -> Input {
    Input {
        target: Arc::new(DisplayTarget {
            session_instance_id: "runtime".into(),
            pane_id: "display".into(),
            source_id: "source".into(),
            source_generation: 1,
        }),
        lane: Arc::new(Lane::default()),
        held: HashMap::new(),
        pointer_modifiers: 0,
        modifier_sent: 0,
        buttons: 0,
        point: (0, 0),
        bare_focus: false,
    }
}

fn confirmed(revision: u64) -> DisplayResponse {
    DisplayResponse::Control {
        control: DisplayControl {
            revision,
            holder: Some(DisplayController::Attachment {
                client_id: "fixture".into(),
            }),
            geometry: Some(GEOMETRY),
        },
    }
}

fn read<T>(rx: &Receiver<T>) -> T {
    rx.recv_timeout(Duration::from_secs(2)).unwrap()
}

#[test]
fn superseded_focus_does_not_dispatch_after_delayed_release_or_connect() {
    for delay_release in [true, false] {
        let mut input = fixture();
        let lane = input.lane.clone();
        let (started, wait) = channel();
        let (advance, gate) = channel();
        let (sent, reads) = channel();
        let (wake, ready) = channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                lane.run(
                    || true,
                    |_, action, admit| {
                        if delay_release == matches!(action, DisplayAction::Release { .. }) {
                            started.send(()).unwrap();
                            read(&gate);
                        }
                        if !admit() {
                            return Ok(None);
                        }
                        let response = match action {
                            DisplayAction::Focus { .. } => confirmed(9),
                            DisplayAction::Release { .. } => DisplayResponse::Applied {},
                            _ => panic!("unexpected gesture: {action:?}"),
                        };
                        sent.send(action).unwrap();
                        Ok(Some(response))
                    },
                    |error| {
                        assert!(error.is_none());
                        wake.send(()).unwrap();
                    },
                );
            });
            if delay_release {
                input.focus().unwrap();
                read(&ready);
                assert_eq!(
                    read(&reads),
                    DisplayAction::Focus {
                        geometry: None,
                        input: None
                    }
                );
            }
            input.focus().unwrap();
            read(&wait);
            input.release();
            drop(input);
            advance.send(()).unwrap();
            if delay_release {
                assert_eq!(
                    read(&reads),
                    DisplayAction::Release {
                        control_revision: 9
                    }
                );
            }
            // No second focus survives retirement; a merely connected request is not admitted.
            assert!(reads.recv_timeout(Duration::from_secs(2)).is_err());
        });
    }
}

#[test]
fn failed_same_target_focus_releases_previous_receipt_and_drops_dependent_tails() {
    let mut input = fixture();
    let lane = input.lane.clone();
    let (wake, ready) = channel();
    let (started, wait) = channel();
    let (advance, gate) = channel();
    let (released, drains) = channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            lane.run(
                || true,
                |_, action, admit| {
                    assert!(admit());
                    match action {
                        DisplayAction::Focus { input: None, .. } => Ok(Some(confirmed(9))),
                        DisplayAction::Focus { input: Some(_), .. } => {
                            started.send(()).unwrap();
                            read(&gate);
                            bail!("first gesture refused")
                        }
                        DisplayAction::Release { control_revision } => {
                            released.send(control_revision).unwrap();
                            Ok(Some(DisplayResponse::Applied {}))
                        }
                        _ => panic!("rejected gesture sent a dependent tail: {action:?}"),
                    }
                },
                |error| {
                    assert!(error.is_none());
                    wake.send(()).unwrap();
                },
            );
        });
        input.focus().unwrap();
        read(&ready);
        input
            .pointer(
                GEOMETRY,
                Some((4, 8)),
                MouseButton::Left,
                MouseAction::Press,
                PointerModifiers::default(),
            )
            .unwrap();
        read(&wait);
        input
            .pointer(
                GEOMETRY,
                Some((8, 8)),
                MouseButton::Left,
                MouseAction::Release,
                PointerModifiers::default(),
            )
            .unwrap();
        advance.send(()).unwrap();
        read(&ready);
        assert_eq!(read(&drains), 9);
        assert!(
            input
                .take_error()
                .unwrap()
                .to_string()
                .contains("first gesture refused")
        );
        assert!(!input.active_gesture());
        drop(input);
    });
}

#[test]
fn modified_first_key_and_subsequent_chord_keep_one_native_modifier_hold() {
    use KeyAction::{Press, Release};
    let mut input = fixture();
    let lane = input.lane.clone();
    let (sent, reads) = channel();
    let key = |name: &str, action, scalar: u32| KeyEvent {
        key: name.into(),
        modifiers: 2,
        text: String::new(),
        action,
        unshifted_codepoint: scalar,
    };
    for event in [
        key("a", Press, 0x61),
        key("a", Release, 0x61),
        key("c", Press, 0x63),
        key("c", Release, 0x63),
        key("ControlRight", Release, 0),
    ] {
        let sides = if event.key == "ControlRight" {
            0
        } else {
            1 << 3
        };
        input.key(GEOMETRY, &event, true, sides).unwrap();
    }
    thread::scope(|scope| {
        scope.spawn(move || {
            lane.run(
                || true,
                |_, action, admit| {
                    assert!(admit());
                    let reply = if matches!(action, DisplayAction::ModifiedFocus { .. }) {
                        confirmed(9)
                    } else {
                        DisplayResponse::Applied {}
                    };
                    sent.send(action).unwrap();
                    Ok(Some(reply))
                },
                |error| assert!(error.is_none()),
            );
        });
        assert_eq!(
            read(&reads),
            DisplayAction::ModifiedFocus {
                geometry: GEOMETRY,
                modifiers: DisplayModifiers::from_bits(1 << 3),
                input: DisplayInput::Key {
                    keysym: 0x61,
                    down: true
                },
            }
        );
        for (keysym, down) in [
            (0x61, false),
            (0x63, true),
            (0x63, false),
            (key::Control_R, false),
        ] {
            assert_eq!(
                read(&reads),
                DisplayAction::Input {
                    control_revision: 9,
                    geometry: GEOMETRY,
                    input: DisplayInput::Key { keysym, down },
                }
            );
        }
        drop(input);
        assert_eq!(
            read(&reads),
            DisplayAction::Release {
                control_revision: 9
            }
        );
    });
}

#[test]
fn aggregate_only_pointer_modifier_is_balanced_without_a_physical_keyup() {
    let mut input = fixture();
    let lane = input.lane.clone();
    let (sent, reads) = channel();
    let pointer = |buttons| DisplayInput::Pointer {
        x: 4,
        y: 8,
        buttons,
    };
    for (action, modifiers) in [
        (MouseAction::Press, PointerModifiers::from_report(0, 2)),
        (MouseAction::Release, PointerModifiers::from_report(0, 2)),
        (MouseAction::Press, PointerModifiers::default()),
    ] {
        input
            .pointer(GEOMETRY, Some((4, 8)), MouseButton::Left, action, modifiers)
            .unwrap();
    }
    thread::scope(|scope| {
        scope.spawn(move || {
            lane.run(
                || true,
                |_, action, admit| {
                    assert!(admit());
                    let reply = match action {
                        DisplayAction::ModifiedFocus { .. } => confirmed(9),
                        DisplayAction::Focus { .. } => confirmed(10),
                        _ => DisplayResponse::Applied {},
                    };
                    sent.send(action).unwrap();
                    Ok(Some(reply))
                },
                |error| assert!(error.is_none()),
            );
        });
        assert_eq!(
            read(&reads),
            DisplayAction::ModifiedFocus {
                geometry: GEOMETRY,
                modifiers: DisplayModifiers::from_bits(1 << 2),
                input: pointer(1),
            }
        );
        for input in [
            pointer(0),
            DisplayInput::Key {
                keysym: key::Control_L,
                down: false,
            },
        ] {
            assert_eq!(
                read(&reads),
                DisplayAction::Input {
                    control_revision: 9,
                    geometry: GEOMETRY,
                    input,
                }
            );
        }
        assert_eq!(
            read(&reads),
            DisplayAction::Focus {
                geometry: Some(GEOMETRY),
                input: Some(pointer(1)),
            }
        );
        drop(input);
        assert_eq!(
            read(&reads),
            DisplayAction::Release {
                control_revision: 10
            }
        );
    });
}
