use super::types::{read_text, write_text};
use super::{Budget, g};
use crate::display::*;
use anyhow::{Result, bail, ensure};
use planus::{Builder, Offset, UnionOffset};

pub(super) fn write_request(
    b: &mut Builder,
    request: &DisplayRequest,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::OperationDisplay>> {
    request.validate()?;
    budget.node(depth)?;
    let target = &request.target;
    let runtime = write_text(b, &target.session_instance_id, budget)?;
    let pane = write_text(b, &target.pane_id, budget)?;
    let source = write_text(b, &target.source_id, budget)?;
    let target = g::DisplayTarget::create(b, runtime, pane, source, target.source_generation);
    let action = match &request.action {
        DisplayAction::Open {} => {
            let offset = g::DisplayOpen::create(b);
            g::DisplayAction::create_display_open(b, offset)
        }
        DisplayAction::Inspect {} => {
            let offset = g::DisplayInspect::create(b);
            g::DisplayAction::create_display_inspect(b, offset)
        }
        DisplayAction::Grant {
            expected_revision,
            agent,
        } => {
            let agent = write_agent(b, agent, budget)?;
            let offset = g::DisplayGrant::create(b, *expected_revision, agent);
            g::DisplayAction::create_display_grant(b, offset)
        }
        DisplayAction::Revoke { expected_revision } => {
            let offset = g::DisplayRevoke::create(b, *expected_revision);
            g::DisplayAction::create_display_revoke(b, offset)
        }
        DisplayAction::Takeover { expected_revision } => {
            let offset = g::DisplayTakeover::create(b, *expected_revision);
            g::DisplayAction::create_display_takeover(b, offset)
        }
        DisplayAction::Focus { geometry, input } => {
            let geometry = write_geometry(b, *geometry)?;
            let input = input.map(|event| write_input(b, event));
            let offset = g::DisplayFocus::create(b, geometry, input);
            g::DisplayAction::create_display_focus(b, offset)
        }
        DisplayAction::ModifiedFocus {
            geometry,
            modifiers,
            input,
        } => {
            let geometry =
                g::DisplayGeometry::create(b, geometry.revision, geometry.width, geometry.height);
            let input = write_input(b, *input);
            let offset = g::DisplayModifiedFocus::create(b, geometry, modifiers.bits(), input);
            g::DisplayAction::create_display_modified_focus(b, offset)
        }
        DisplayAction::Input {
            control_revision,
            geometry,
            input,
        } => {
            let geometry =
                g::DisplayGeometry::create(b, geometry.revision, geometry.width, geometry.height);
            let input = write_input(b, *input);
            let offset = g::DisplaySend::create(b, *control_revision, geometry, input);
            g::DisplayAction::create_display_send(b, offset)
        }
        DisplayAction::Release { control_revision } => {
            let offset = g::DisplayRelease::create(b, *control_revision);
            g::DisplayAction::create_display_release(b, offset)
        }
        DisplayAction::Viewport {} => {
            let offset = g::DisplayViewport::create(b);
            g::DisplayAction::create_display_viewport(b, offset)
        }
    };
    Ok(g::OperationDisplay::create(b, target, action))
}

pub(super) fn read_request(
    value: g::OperationDisplayRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<DisplayRequest> {
    budget.node(depth)?;
    let target = value.target()?;
    let target = DisplayTarget {
        session_instance_id: read_id(target.session_instance_id()?, budget)?,
        pane_id: read_id(target.pane_id()?, budget)?,
        source_id: read_id(target.source_id()?, budget)?,
        source_generation: target.source_generation()?,
    };
    let action = match value.action()? {
        g::DisplayActionRef::DisplayOpen(_) => DisplayAction::Open {},
        g::DisplayActionRef::DisplayInspect(_) => DisplayAction::Inspect {},
        g::DisplayActionRef::DisplayGrant(v) => DisplayAction::Grant {
            expected_revision: v.expected_revision()?,
            agent: read_agent(v.agent()?, budget)?,
        },
        g::DisplayActionRef::DisplayRevoke(v) => DisplayAction::Revoke {
            expected_revision: v.expected_revision()?,
        },
        g::DisplayActionRef::DisplayTakeover(v) => DisplayAction::Takeover {
            expected_revision: v.expected_revision()?,
        },
        g::DisplayActionRef::DisplayFocus(v) => DisplayAction::Focus {
            geometry: read_geometry(v.geometry()?)?,
            input: v.input()?.map(read_input).transpose()?,
        },
        g::DisplayActionRef::DisplayModifiedFocus(v) => DisplayAction::ModifiedFocus {
            geometry: decode_geometry(v.geometry()?)?,
            modifiers: DisplayModifiers::from_bits(v.modifiers()?),
            input: read_input(v.input()?)?,
        },
        g::DisplayActionRef::DisplaySend(v) => {
            let geometry = v.geometry()?;
            let input = read_input(v.input()?)?;
            DisplayAction::Input {
                control_revision: v.control_revision()?,
                geometry: DisplayGeometry {
                    revision: geometry.revision()?,
                    width: geometry.width()?,
                    height: geometry.height()?,
                },
                input,
            }
        }
        g::DisplayActionRef::DisplayRelease(v) => DisplayAction::Release {
            control_revision: v.control_revision()?,
        },
        g::DisplayActionRef::DisplayViewport(_) => DisplayAction::Viewport {},
    };
    let request = DisplayRequest { target, action };
    request.validate()?;
    Ok(request)
}

pub(super) fn write_response(
    b: &mut Builder,
    response: &DisplayResponse,
    budget: &mut Budget,
) -> Result<UnionOffset<g::DisplayResponse>> {
    Ok(match response {
        DisplayResponse::Opened {
            geometry,
            supports_wheel_notch,
        } => {
            let geometry = write_geometry(b, *geometry)?;
            let offset = g::DisplayOpened::create(b, geometry, *supports_wheel_notch);
            g::DisplayResponse::create_display_opened(b, offset)
        }
        DisplayResponse::Control { control } => {
            ensure!(control.revision != 0, "missing display control revision");
            let holder = match &control.holder {
                Some(DisplayController::Attachment { client_id }) => {
                    validate_id(client_id)?;
                    let client_id = write_text(b, client_id, budget)?;
                    let offset = g::DisplayAttachment::create(b, client_id);
                    Some(g::DisplayController::create_display_attachment(b, offset))
                }
                Some(DisplayController::Agent { agent }) => {
                    let offset = write_agent(b, agent, budget)?;
                    Some(g::DisplayController::create_display_agent(b, offset))
                }
                None => None,
            };
            let geometry = write_geometry(b, control.geometry)?;
            let offset = g::DisplayControl::create(b, control.revision, holder, geometry);
            g::DisplayResponse::create_display_control(b, offset)
        }
        DisplayResponse::Applied {} => {
            let offset = g::DisplayApplied::create(b);
            g::DisplayResponse::create_display_applied(b, offset)
        }
        DisplayResponse::ViewportOpened {} => {
            let offset = g::DisplayViewportOpened::create(b);
            g::DisplayResponse::create_display_viewport_opened(b, offset)
        }
    })
}

pub(super) fn read_response(
    response: g::DisplayResponseRef<'_>,
    budget: &mut Budget,
) -> Result<DisplayResponse> {
    Ok(match response {
        g::DisplayResponseRef::DisplayOpened(v) => DisplayResponse::Opened {
            geometry: read_geometry(v.geometry()?)?,
            supports_wheel_notch: v.supports_wheel_notch()?,
        },
        g::DisplayResponseRef::DisplayControl(v) => {
            let revision = v.revision()?;
            ensure!(revision != 0, "missing display control revision");
            let holder = match v.holder()? {
                Some(g::DisplayControllerRef::DisplayAttachment(v)) => {
                    Some(DisplayController::Attachment {
                        client_id: read_id(v.client_id()?, budget)?,
                    })
                }
                Some(g::DisplayControllerRef::DisplayAgent(v)) => Some(DisplayController::Agent {
                    agent: read_agent(v, budget)?,
                }),
                None => None,
            };
            let geometry = read_geometry(v.geometry()?)?;
            DisplayResponse::Control {
                control: DisplayControl {
                    revision,
                    holder,
                    geometry,
                },
            }
        }
        g::DisplayResponseRef::DisplayApplied(_) => DisplayResponse::Applied {},
        g::DisplayResponseRef::DisplayViewportOpened(_) => DisplayResponse::ViewportOpened {},
    })
}

fn write_input(b: &mut Builder, input: DisplayInput) -> UnionOffset<g::DisplayInput> {
    match input {
        DisplayInput::Key { keysym, down } => {
            let offset = g::DisplayKey::create(b, keysym, down);
            g::DisplayInput::create_display_key(b, offset)
        }
        DisplayInput::Pointer { x, y, buttons } => {
            let offset = g::DisplayPointer::create(b, x, y, buttons);
            g::DisplayInput::create_display_pointer(b, offset)
        }
        DisplayInput::Wheel {
            x,
            y,
            direction,
            buttons,
        } => {
            let direction = match direction {
                DisplayWheelDirection::Up => g::DisplayWheelDirection::Up,
                DisplayWheelDirection::Down => g::DisplayWheelDirection::Down,
                DisplayWheelDirection::Left => g::DisplayWheelDirection::Left,
                DisplayWheelDirection::Right => g::DisplayWheelDirection::Right,
            };
            let offset = g::DisplayWheel::create(b, x, y, direction, buttons);
            g::DisplayInput::create_display_wheel(b, offset)
        }
    }
}

fn read_input(input: g::DisplayInputRef<'_>) -> Result<DisplayInput> {
    Ok(match input {
        g::DisplayInputRef::DisplayKey(key) => DisplayInput::Key {
            keysym: key.keysym()?,
            down: key.down()?,
        },
        g::DisplayInputRef::DisplayPointer(pointer) => DisplayInput::Pointer {
            x: pointer.x()?,
            y: pointer.y()?,
            buttons: pointer.buttons()?,
        },
        g::DisplayInputRef::DisplayWheel(wheel) => DisplayInput::Wheel {
            x: wheel.x()?,
            y: wheel.y()?,
            direction: match wheel.direction()? {
                g::DisplayWheelDirection::Unspecified => bail!("missing display wheel direction"),
                g::DisplayWheelDirection::Up => DisplayWheelDirection::Up,
                g::DisplayWheelDirection::Down => DisplayWheelDirection::Down,
                g::DisplayWheelDirection::Left => DisplayWheelDirection::Left,
                g::DisplayWheelDirection::Right => DisplayWheelDirection::Right,
            },
            buttons: wheel.buttons()?,
        },
    })
}

fn write_geometry(
    b: &mut Builder,
    geometry: Option<DisplayGeometry>,
) -> Result<Option<Offset<g::DisplayGeometry>>> {
    geometry
        .map(|v| {
            v.validate()?;
            Ok(g::DisplayGeometry::create(b, v.revision, v.width, v.height))
        })
        .transpose()
}

fn read_geometry(value: Option<g::DisplayGeometryRef<'_>>) -> Result<Option<DisplayGeometry>> {
    value.map(decode_geometry).transpose()
}

fn decode_geometry(v: g::DisplayGeometryRef<'_>) -> Result<DisplayGeometry> {
    let geometry = DisplayGeometry {
        revision: v.revision()?,
        width: v.width()?,
        height: v.height()?,
    };
    geometry.validate()?;
    Ok(geometry)
}

fn write_agent(
    b: &mut Builder,
    agent: &DisplayAgent,
    budget: &mut Budget,
) -> Result<Offset<g::DisplayAgent>> {
    agent.validate()?;
    let launch = write_text(b, &agent.launch_id, budget)?;
    Ok(g::DisplayAgent::create(b, launch, agent.binding_generation))
}

fn read_agent(value: g::DisplayAgentRef<'_>, budget: &mut Budget) -> Result<DisplayAgent> {
    let agent = DisplayAgent {
        launch_id: read_id(value.launch_id()?, budget)?,
        binding_generation: value.binding_generation()?,
    };
    agent.validate()?;
    Ok(agent)
}

fn read_id(value: &str, budget: &mut Budget) -> Result<String> {
    validate_id(value)?;
    read_text(value, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{
        self, CAP_DISPLAY_ACCESS, Codec, HEADER_LEN, Kind, MAX_REQUEST, SUPPORTED_CAPABILITIES,
        framing::{CAP_DISPLAY_WHEEL_NOTCH, frame_payload_len_with_capabilities},
    };
    use crate::{AgentRequest, ClientAuthority, Operation, Request};

    fn target() -> DisplayTarget {
        DisplayTarget {
            session_instance_id: "runtime".into(),
            pane_id: "pane".into(),
            source_id: "source".into(),
            source_generation: 19,
        }
    }

    #[test]
    fn graphical_stream_open_requires_native_display_capability() {
        let request = DisplayRequest {
            target: target(),
            action: DisplayAction::Open {},
        };
        let client = ClientAuthority {
            client_id: "client".into(),
            token: "secret".into(),
        };
        let mut codec = Codec::new();
        let body = codec
            .encode_client_request(
                &client,
                &Operation::Display {
                    request: request.clone(),
                },
            )
            .unwrap();
        let frame = wire::encode_frame(Kind::Request, body).unwrap();
        let header = &frame[..HEADER_LEN];
        assert!(
            frame_payload_len_with_capabilities(
                header,
                Kind::Request,
                MAX_REQUEST,
                SUPPORTED_CAPABILITIES
            )
            .is_err()
        );
        assert!(
            frame_payload_len_with_capabilities(
                header,
                Kind::Request,
                MAX_REQUEST,
                SUPPORTED_CAPABILITIES | CAP_DISPLAY_ACCESS
            )
            .is_ok()
        );
        let decoded = wire::decode_request(body).unwrap();
        assert!(
            matches!(decoded.operation, Operation::Client { request: op, .. }
            if matches!(op.as_ref(), Operation::Display { request: actual } if &request == actual))
        );
    }

    #[test]
    fn typed_agent_input_keeps_both_fences_and_source_coordinates() {
        let request = DisplayRequest {
            target: target(),
            action: DisplayAction::Input {
                control_revision: 10,
                geometry: DisplayGeometry {
                    revision: 3,
                    width: 640,
                    height: 480,
                },
                input: DisplayInput::Wheel {
                    x: 639,
                    y: 479,
                    direction: DisplayWheelDirection::Left,
                    buttons: 1,
                },
            },
        };
        let mut codec = Codec::new();
        let body = codec
            .encode_request(&Request::new(Operation::Agent {
                launch_id: "launch".into(),
                token: "secret".into(),
                guard: None,
                request: AgentRequest::Display {
                    request: Box::new(request.clone()),
                },
            }))
            .unwrap();
        let frame = wire::encode_frame(Kind::Request, body).unwrap();
        let legacy = SUPPORTED_CAPABILITIES | CAP_DISPLAY_ACCESS;
        let header = &frame[..HEADER_LEN];
        assert!(
            frame_payload_len_with_capabilities(header, Kind::Request, MAX_REQUEST, legacy)
                .is_err()
        );
        assert!(
            frame_payload_len_with_capabilities(
                header,
                Kind::Request,
                MAX_REQUEST,
                legacy | CAP_DISPLAY_WHEEL_NOTCH
            )
            .is_ok()
        );
        let decoded = wire::decode_request(body).unwrap();
        assert!(matches!(decoded.operation, Operation::Agent {
            request: AgentRequest::Display { request: actual }, ..
        } if *actual == request));
    }

    #[test]
    fn focus_applies_one_wheel_notch_only_with_geometry_and_peer_support() {
        let geometry = DisplayGeometry {
            revision: 3,
            width: 640,
            height: 480,
        };
        let notch = |buttons| DisplayInput::Wheel {
            x: 639,
            y: 479,
            direction: DisplayWheelDirection::Down,
            buttons,
        };
        let request = DisplayRequest {
            target: target(),
            action: DisplayAction::Focus {
                geometry: Some(geometry),
                input: Some(notch(0)),
            },
        };
        let mut codec = Codec::new();
        let body = codec
            .encode_request(&Request::new(Operation::Display {
                request: request.clone(),
            }))
            .unwrap();
        let frame = wire::encode_frame(Kind::Request, body).unwrap();
        let legacy = SUPPORTED_CAPABILITIES | CAP_DISPLAY_ACCESS;
        assert!(
            frame_payload_len_with_capabilities(
                &frame[..HEADER_LEN],
                Kind::Request,
                MAX_REQUEST,
                legacy
            )
            .is_err()
        );
        assert!(matches!(wire::decode_request(body).unwrap().operation,
            Operation::Display { request: actual } if request == actual));
        for action in [
            DisplayAction::Focus {
                geometry: None,
                input: Some(notch(0)),
            },
            DisplayAction::Focus {
                geometry: Some(geometry),
                input: Some(notch(1)),
            },
            DisplayAction::ModifiedFocus {
                geometry,
                modifiers: DisplayModifiers::from_bits(1 << 3),
                input: notch(1),
            },
        ] {
            let invalid = DisplayRequest {
                target: target(),
                action,
            };
            assert!(
                codec
                    .encode_request(&Request::new(Operation::Display { request: invalid }))
                    .is_err()
            );
        }
    }

    #[test]
    fn modified_focus_keeps_native_modifier_sides_and_requires_a_first_press() {
        let geometry = DisplayGeometry {
            revision: 3,
            width: 640,
            height: 480,
        };
        let modifiers = DisplayModifiers::from_bits(0b0000_1001);
        let press = DisplayInput::Pointer {
            x: 100,
            y: 120,
            buttons: 1,
        };
        let encode = |input| Operation::Display {
            request: DisplayRequest {
                target: target(),
                action: DisplayAction::ModifiedFocus {
                    geometry,
                    modifiers,
                    input,
                },
            },
        };
        let mut codec = Codec::new();
        let request = Request::new(encode(press));
        let frame = codec.encode_request(&request).unwrap();
        assert!(matches!(wire::decode_request(frame).unwrap().operation,
            Operation::Display { request: DisplayRequest { action: DisplayAction::ModifiedFocus {
                modifiers: actual, geometry: exact, input
            }, .. } } if actual == modifiers && exact == geometry && input == press));
        for invalid in [
            DisplayInput::Pointer {
                x: 100,
                y: 120,
                buttons: 0,
            },
            DisplayInput::Key {
                keysym: 0x61,
                down: false,
            },
        ] {
            assert!(
                codec
                    .encode_request(&Request::new(encode(invalid)))
                    .is_err()
            );
        }
    }

    #[test]
    fn graphical_input_rejects_coordinates_outside_source() {
        let mut b = Builder::new();
        let runtime = b.create_string("runtime");
        let pane = b.create_string("pane");
        let source = b.create_string("source");
        let target = g::DisplayTarget::create(&mut b, runtime, pane, source, 1);
        let geometry = g::DisplayGeometry::create(&mut b, 1, 640, 480);
        let event = g::DisplayPointer::create(&mut b, 640, 479, 1);
        let event = g::DisplayInput::create_display_pointer(&mut b, event);
        let send = g::DisplaySend::create(&mut b, 1, geometry, event);
        let action = g::DisplayAction::create_display_send(&mut b, send);
        let display = g::OperationDisplay::create(&mut b, target, action);
        let operation = g::Operation::create_operation_display(&mut b, display);
        let root = g::Request::create(
            &mut b,
            crate::PROTOCOL_VERSION,
            operation,
            false,
            false,
            false,
        );
        let err = wire::decode_request(b.finish(root, None)).unwrap_err();
        assert!(format!("{err:#}").contains("outside the source pixels"));
    }
}
