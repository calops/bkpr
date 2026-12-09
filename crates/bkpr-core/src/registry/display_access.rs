//! Runtime-only control state, owned by the source's serialized input path.

mod broker;
mod caller;
mod gesture;
mod observe;
mod observe_source;

pub(super) use broker::Access;

use super::sessions::ClientLease;
use crate::control_lease::ControlLease;
use anyhow::{Context, Result, ensure};
use bkpr_protocol::display::{
    DisplayAgent, DisplayControl, DisplayController, DisplayGeometry, DisplayInput,
    DisplayModifiers,
};
use gesture::Gesture;
use std::sync::Arc;

const FOCUS_EVENTS: usize = DisplayModifiers::KEYSYMS.len() + 1;

pub(super) enum Holder {
    Attachment(Arc<ClientLease>),
    Agent {
        agent: DisplayAgent,
        lease: ControlLease,
    },
}

pub(super) enum Principal<'a> {
    Attachment(&'a Arc<ClientLease>),
    Agent {
        launch_id: &'a str,
        binding_generation: u64,
        lease: &'a ControlLease,
    },
}

impl Holder {
    fn principal(&self) -> Principal<'_> {
        match self {
            Self::Attachment(client) => Principal::Attachment(client),
            Self::Agent { agent, lease } => Principal::Agent {
                launch_id: &agent.launch_id,
                binding_generation: agent.binding_generation,
                lease,
            },
        }
    }

    fn descriptor(&self) -> DisplayController {
        match self {
            Self::Attachment(client) => DisplayController::Attachment {
                client_id: client.id.clone(),
            },
            Self::Agent { agent, .. } => DisplayController::Agent {
                agent: agent.clone(),
            },
        }
    }
}

impl Principal<'_> {
    fn ensure_live(&self) -> Result<()> {
        match self {
            Self::Attachment(client) => {
                ensure!(client.role_connected(), "display attachment ended");
                Ok(())
            }
            Self::Agent { lease, .. } => lease.ensure_active(),
        }
    }

    fn matches(&self, holder: &Holder) -> bool {
        match (self, holder) {
            (Self::Attachment(client), Holder::Attachment(holder)) => Arc::ptr_eq(client, holder),
            (
                Self::Agent {
                    launch_id,
                    binding_generation,
                    lease,
                },
                Holder::Agent {
                    agent,
                    lease: held_lease,
                },
            ) => {
                *launch_id == agent.launch_id
                    && *binding_generation == agent.binding_generation
                    && lease.same_authority(held_lease)
            }
            _ => false,
        }
    }
}

pub(super) struct Control {
    revision: u64,
    focus_activity: u64,
    holder: Option<Holder>,
    gesture: Gesture,
}

impl Control {
    // The launcher supplies the authenticated creator only for a managed source.
    pub(super) fn new(creator: Option<(DisplayAgent, ControlLease)>) -> Self {
        let holder = creator.and_then(|(agent, lease)| {
            lease.ensure_active().ok()?;
            Some(Holder::Agent { agent, lease })
        });
        Self {
            revision: 1,
            focus_activity: 0,
            holder,
            gesture: Gesture::default(),
        }
    }

    pub(super) fn snapshot(&self) -> DisplayControl {
        DisplayControl {
            revision: self.revision,
            holder: self.holder.as_ref().map(Holder::descriptor),
            geometry: None,
        }
    }

    fn retire_input(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.holder = None;
        self.gesture = Gesture::default();
    }

    pub(super) fn replace(
        &mut self,
        expected: u64,
        holder: Option<Holder>,
        geometry: DisplayGeometry,
        send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<DisplayControl> {
        ensure!(expected == self.revision, "stale display control revision");
        if let Some(holder) = &holder {
            holder.principal().ensure_live()?;
        }
        if match (&holder, &self.holder) {
            (Some(proposed), Some(current)) => proposed.principal().matches(current),
            (None, None) => true,
            _ => false,
        } {
            return Ok(self.snapshot());
        }
        self.install(holder, geometry, send)
    }

    fn install(
        &mut self,
        holder: Option<Holder>,
        geometry: DisplayGeometry,
        send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<DisplayControl> {
        let revision = self
            .revision
            .checked_add(1)
            .context("display control revision exhausted")?;
        self.gesture.release(geometry, send)?;
        self.revision = revision;
        self.holder = None;
        if let Some(holder) = &holder {
            holder.principal().ensure_live()?;
        }
        self.holder = holder;
        Ok(self.snapshot())
    }

    pub(super) fn focus(
        &mut self,
        client: &Arc<ClientLease>,
        activity: u64,
        observed: Option<DisplayGeometry>,
        current: DisplayGeometry,
        first: Option<(DisplayModifiers, DisplayInput)>,
        mut send: impl FnMut(&[DisplayInput]) -> Result<()>,
    ) -> Result<DisplayControl> {
        ensure!(
            observed.is_none_or(|stamp| stamp == current),
            "stale display geometry"
        );
        ensure!(
            !matches!(first, Some((_, DisplayInput::Wheel { buttons, .. })) if buttons != 0),
            "display focus releases held buttons before the wheel notch"
        );
        ensure!(activity > self.focus_activity, "stale display activation");
        Principal::Attachment(client).ensure_live()?;
        let revision = self
            .revision
            .checked_add(1)
            .context("display control revision exhausted")?;
        let mut next = Gesture::default();
        let mut events = [DisplayInput::Pointer {
            x: 0,
            y: 0,
            buttons: 0,
        }; FOCUS_EVENTS];
        let mut count = 0;
        if let Some((modifiers, input)) = first {
            for event in modifiers.presses().chain(std::iter::once(input)) {
                next.write(current, event, |_| Ok(()))?;
                events[count] = event;
                count += 1;
            }
        }
        self.gesture.release(current, |event| send(&[event]))?;
        Principal::Attachment(client).ensure_live()?;
        if count != 0 {
            send(&events[..count])?;
        }
        self.revision = revision;
        self.focus_activity = activity;
        self.holder = Some(Holder::Attachment(client.clone()));
        self.gesture = next;
        Ok(self.snapshot())
    }

    pub(super) fn revoke_retired(
        &mut self,
        geometry: DisplayGeometry,
        send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        if self
            .holder
            .as_ref()
            .is_some_and(|holder| holder.principal().ensure_live().is_err())
        {
            self.replace(self.revision, None, geometry, send)?;
        }
        Ok(())
    }

    fn check(&self, principal: Principal<'_>, expected: u64) -> Result<()> {
        ensure!(expected == self.revision, "stale display control revision");
        ensure!(
            self.holder
                .as_ref()
                .is_some_and(|holder| principal.matches(holder)),
            "caller does not control this display"
        );
        principal.ensure_live()
    }

    pub(super) fn input(
        &mut self,
        principal: Principal<'_>,
        expected: u64,
        observed: DisplayGeometry,
        current: DisplayGeometry,
        event: DisplayInput,
        send: impl FnOnce(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        self.check(principal, expected)?;
        ensure!(observed == current, "stale display geometry");
        self.gesture.write(current, event, send)
    }

    pub(super) fn release(
        &mut self,
        principal: Principal<'_>,
        expected: u64,
        current: DisplayGeometry,
        send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        self.check(principal, expected)?;
        self.gesture.release(current, send)
    }

    fn resize(
        &mut self,
        geometry: DisplayGeometry,
        send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        self.gesture.release(geometry, send)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;

    #[cfg(target_os = "linux")]
    #[test]
    fn retired_creator_binding_releases_input_and_does_not_transfer_control() {
        let process = crate::harness_process::process(std::process::id() as i32)
            .unwrap()
            .unwrap();
        let original = ControlLease::default();
        original.bind(&process, &process).unwrap();
        let agent = DisplayAgent {
            launch_id: "creator".into(),
            binding_generation: 1,
        };
        let mut control = Control::new(Some((agent.clone(), original.clone())));
        let initial = control.snapshot();
        assert_eq!(initial.holder, Some(DisplayController::Agent { agent }));
        let geometry = DisplayGeometry {
            revision: 1,
            width: 640,
            height: 480,
        };
        let key = DisplayInput::Key {
            keysym: 0xffe1,
            down: true,
        };
        control
            .input(
                Principal::Agent {
                    launch_id: "creator",
                    binding_generation: 1,
                    lease: &original,
                },
                initial.revision,
                geometry,
                geometry,
                key,
                |_| Ok(()),
            )
            .unwrap();
        original.revoke();
        let mut releases = Vec::new();
        control
            .revoke_retired(geometry, |event| {
                releases.push(event);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            releases,
            [DisplayInput::Key {
                keysym: 0xffe1,
                down: false
            }]
        );
        let vacant = control.snapshot();
        assert!(vacant.revision > initial.revision && vacant.holder.is_none());

        let replacement = ControlLease::default();
        replacement.bind(&process, &process).unwrap();
        let principal = || Principal::Agent {
            launch_id: "creator",
            binding_generation: 2,
            lease: &replacement,
        };
        assert!(
            control
                .input(
                    principal(),
                    vacant.revision,
                    geometry,
                    geometry,
                    key,
                    |_| { panic!("new conversation inherited creator control") }
                )
                .is_err()
        );
        let granted = control
            .replace(
                vacant.revision,
                Some(Holder::Agent {
                    agent: DisplayAgent {
                        launch_id: "creator".into(),
                        binding_generation: 2,
                    },
                    lease: replacement.clone(),
                }),
                geometry,
                |_| Ok(()),
            )
            .unwrap();
        control
            .input(
                principal(),
                granted.revision,
                geometry,
                geometry,
                key,
                |_| Ok(()),
            )
            .unwrap();
    }

    #[test]
    fn deliberate_focus_applies_first_press_only_if_the_painted_geometry_is_current() {
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::open(&root.path().join("state")).unwrap();
        let (first, _first_socket) = registry.test_role_client();
        let (second, _second_socket) = registry.test_role_client();
        let mut control = Control::new(None);
        let geometry = DisplayGeometry {
            revision: 3,
            width: 640,
            height: 480,
        };
        let stale = DisplayGeometry {
            revision: 1,
            ..geometry
        };
        let old_press = DisplayInput::Pointer {
            x: 80,
            y: 60,
            buttons: 1,
        };
        let notch = DisplayInput::Wheel {
            x: 30,
            y: 40,
            direction: bkpr_protocol::display::DisplayWheelDirection::Up,
            buttons: 0,
        };
        let mut writes = Vec::new();
        let first_activity = crate::authority::next_activity();
        let initial = control
            .focus(
                &first,
                first_activity,
                Some(geometry),
                geometry,
                Some((DisplayModifiers::default(), old_press)),
                |events| {
                    writes.extend_from_slice(events);
                    Ok(())
                },
            )
            .unwrap();
        assert!(
            control
                .focus(
                    &second,
                    crate::authority::next_activity(),
                    Some(stale),
                    geometry,
                    Some((DisplayModifiers::default(), notch)),
                    |_| { panic!("stale focus sent input or released the controller") }
                )
                .is_err()
        );
        assert_eq!(control.snapshot(), initial);
        let modifiers = DisplayModifiers::from_bits(0b0000_1001);
        let shift = DisplayInput::Key {
            keysym: 0xffe1,
            down: true,
        };
        let control_right = DisplayInput::Key {
            keysym: 0xffe4,
            down: true,
        };
        let old_release = DisplayInput::Pointer {
            x: 80,
            y: 60,
            buttons: 0,
        };
        assert!(
            control
                .focus(
                    &second,
                    crate::authority::next_activity(),
                    Some(geometry),
                    geometry,
                    Some((modifiers, notch)),
                    |events| {
                        match events {
                            [event] if *event == old_release => {
                                writes.push(*event);
                                Ok(())
                            }
                            [a, b, c] if [*a, *b, *c] == [shift, control_right, notch] => {
                                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into())
                            }
                            _ => panic!("sent part of the unconfirmed gesture"),
                        }
                    },
                )
                .is_err()
        );
        assert_eq!(control.snapshot(), initial);
        let newer = control
            .focus(
                &second,
                crate::authority::next_activity(),
                Some(geometry),
                geometry,
                Some((modifiers, notch)),
                |events| {
                    assert_eq!(events, [shift, control_right, notch]);
                    writes.extend_from_slice(events);
                    Ok(())
                },
            )
            .unwrap();
        assert!(
            control
                .focus(
                    &first,
                    first_activity,
                    Some(geometry),
                    geometry,
                    Some((DisplayModifiers::default(), old_press)),
                    |_| { panic!("a displaced activity sent input") }
                )
                .is_err()
        );
        assert_eq!(control.snapshot(), newer);
        assert_eq!(
            writes,
            [old_press, old_release, shift, control_right, notch]
        );
        assert_eq!(newer.revision, initial.revision + 1);
        assert!(
            control
                .release(
                    Principal::Attachment(&first),
                    initial.revision,
                    geometry,
                    |_| { panic!("displaced gesture wrote a release") }
                )
                .is_err()
        );
    }

    #[test]
    fn takeover_releases_the_old_gesture_and_fences_old_pixels_and_attachment() {
        let root = tempfile::tempdir().unwrap();
        let registry = Registry::open(&root.path().join("state")).unwrap();
        let (first, _first_socket) = registry.test_role_client();
        let (second, second_socket) = registry.test_role_client();
        let mut control = Control::new(None);
        let mut writes = Vec::new();
        let geometry = DisplayGeometry {
            revision: 1,
            width: 640,
            height: 480,
        };
        let drag = DisplayInput::Pointer {
            x: 82,
            y: 63,
            buttons: 1,
        };
        let initial = control.snapshot();
        assert!(
            control
                .input(
                    Principal::Attachment(&first),
                    initial.revision,
                    geometry,
                    geometry,
                    drag,
                    |event| {
                        writes.push(event);
                        Ok(())
                    }
                )
                .is_err()
        );
        assert!(writes.is_empty());

        let held = control
            .replace(
                initial.revision,
                Some(Holder::Attachment(first.clone())),
                geometry,
                |event| {
                    writes.push(event);
                    Ok(())
                },
            )
            .unwrap();
        control
            .input(
                Principal::Attachment(&first),
                held.revision,
                geometry,
                geometry,
                drag,
                |event| {
                    writes.push(event);
                    Ok(())
                },
            )
            .unwrap();

        let current = DisplayGeometry {
            revision: 3,
            ..geometry
        };
        let latest = control
            .replace(
                held.revision,
                Some(Holder::Attachment(second.clone())),
                current,
                |event| {
                    writes.push(event);
                    Ok(())
                },
            )
            .unwrap();
        let released = DisplayInput::Pointer {
            x: 82,
            y: 63,
            buttons: 0,
        };
        assert_eq!(writes, [drag, released]);

        for (caller, revision, pixels) in [
            (&first, latest.revision, current),
            (&second, held.revision, current),
            (&second, latest.revision, geometry),
        ] {
            assert!(
                control
                    .input(
                        Principal::Attachment(caller),
                        revision,
                        pixels,
                        current,
                        drag,
                        |event| {
                            writes.push(event);
                            Ok(())
                        }
                    )
                    .is_err()
            );
        }
        assert_eq!(writes, [drag, released]);

        control
            .input(
                Principal::Attachment(&second),
                latest.revision,
                current,
                current,
                drag,
                |event| {
                    writes.push(event);
                    Ok(())
                },
            )
            .unwrap();
        second_socket.shutdown(std::net::Shutdown::Both).unwrap();
        drop(second_socket);
        control
            .revoke_retired(current, |event| {
                writes.push(event);
                Ok(())
            })
            .unwrap();
        assert_eq!(writes, [drag, released, drag, released]);
        assert!(control.snapshot().holder.is_none());
    }
}
