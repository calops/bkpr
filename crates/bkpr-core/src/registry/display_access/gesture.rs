use anyhow::{Result, ensure};
use bkpr_protocol::display::{DisplayGeometry, DisplayInput};

const MAX_PRESSED_KEYS: usize = 64;

// Only the source's serialized input path owns this state. Commit a change
// after its complete write; an ambiguous write retires the whole connection.
pub(super) struct Gesture {
    keys: [u32; MAX_PRESSED_KEYS],
    held: usize,
    pointer: (u16, u16, u8),
}

impl Default for Gesture {
    fn default() -> Self {
        Self {
            keys: [0; MAX_PRESSED_KEYS],
            held: 0,
            pointer: (0, 0, 0),
        }
    }
}

impl Gesture {
    pub(super) fn write(
        &mut self,
        geometry: DisplayGeometry,
        event: DisplayInput,
        send: impl FnOnce(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        event.validate(geometry)?;
        match event {
            DisplayInput::Key { keysym, down } => {
                let held = self.keys[..self.held].iter().position(|&key| key == keysym);
                match (down, held) {
                    (true, None) => {
                        ensure!(self.held < MAX_PRESSED_KEYS, "too many held display keys");
                        send(event)?;
                        self.keys[self.held] = keysym;
                        self.held += 1;
                    }
                    (false, None) => return Ok(()),
                    (_, held) => {
                        send(event)?;
                        if let (false, Some(index)) = (down, held) {
                            self.keys.copy_within(index + 1..self.held, index);
                            self.held -= 1;
                        }
                    }
                }
            }
            DisplayInput::Pointer { x, y, buttons } => {
                send(event)?;
                self.pointer = (x, y, buttons);
            }
            DisplayInput::Wheel { x, y, buttons, .. } => {
                ensure!(buttons == self.pointer.2, "stale held display buttons");
                send(event)?;
                self.pointer = (x, y, buttons);
            }
        }
        Ok(())
    }

    pub(super) fn release(
        &mut self,
        geometry: DisplayGeometry,
        mut send: impl FnMut(DisplayInput) -> Result<()>,
    ) -> Result<()> {
        geometry.validate()?;
        let (x, y, buttons) = self.pointer;
        if buttons != 0 {
            send(DisplayInput::Pointer {
                x: x.min(geometry.width - 1),
                y: y.min(geometry.height - 1),
                buttons: 0,
            })?;
            self.pointer.2 = 0;
        }
        while self.held != 0 {
            let index = self.held - 1;
            send(DisplayInput::Key {
                keysym: self.keys[index],
                down: false,
            })?;
            self.held = index;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_at_new_pointer_position_preserves_held_button_until_release() {
        let mut gesture = Gesture::default();
        let geometry = DisplayGeometry {
            revision: 1,
            width: 100,
            height: 100,
        };
        let press = DisplayInput::Pointer {
            x: 1,
            y: 2,
            buttons: 1,
        };
        let mut writes = Vec::new();
        let mut send = |input| {
            writes.push(input);
            Ok(())
        };
        gesture.write(geometry, press, &mut send).unwrap();
        let notch = |buttons| DisplayInput::Wheel {
            x: 30,
            y: 40,
            direction: bkpr_protocol::display::DisplayWheelDirection::Down,
            buttons,
        };
        assert!(gesture.write(geometry, notch(0), &mut send).is_err());
        assert!(
            gesture
                .write(geometry, notch(1), |_| Err(std::io::Error::from(
                    std::io::ErrorKind::WouldBlock
                )
                .into()))
                .is_err()
        );
        gesture.write(geometry, notch(1), &mut send).unwrap();
        gesture.release(geometry, &mut send).unwrap();
        assert_eq!(
            writes,
            [
                press,
                notch(1),
                DisplayInput::Pointer {
                    x: 30,
                    y: 40,
                    buttons: 0
                },
            ]
        );
    }

    #[test]
    fn interrupted_drag_releases_buttons_and_chord_in_source_order() {
        let mut gesture = Gesture::default();
        let geometry = DisplayGeometry {
            revision: 1,
            width: 120,
            height: 100,
        };
        let shift = 0xffe1;
        let key = u32::from(b'a');
        for event in [
            DisplayInput::Key {
                keysym: shift,
                down: true,
            },
            DisplayInput::Key {
                keysym: key,
                down: true,
            },
            DisplayInput::Pointer {
                x: 100,
                y: 80,
                buttons: 1,
            },
        ] {
            gesture.write(geometry, event, |_| Ok(())).unwrap();
        }
        let mut releases = Vec::new();
        let resized = DisplayGeometry {
            revision: 2,
            width: 60,
            height: 50,
        };
        let error = gesture
            .release(resized, |event| {
                if !releases.is_empty() {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
                }
                releases.push(event);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        gesture
            .release(resized, |event| {
                releases.push(event);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            releases,
            [
                DisplayInput::Pointer {
                    x: 59,
                    y: 49,
                    buttons: 0
                },
                DisplayInput::Key {
                    keysym: key,
                    down: false
                },
                DisplayInput::Key {
                    keysym: shift,
                    down: false
                },
            ]
        );
    }
}
