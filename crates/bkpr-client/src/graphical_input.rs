use crate::transport::Endpoint;
use anyhow::{Result, bail};
use bkpr_protocol::{KeyAction, KeyEvent, MouseAction, MouseButton, display::*};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
};
use xkeysym::{Keysym, key};

const MAX_QUEUE: usize = 32;
const MAX_HELD_KEYS: usize = 32;
const MODIFIERS: [(u16, u32); 4] = [
    (1, key::Shift_L),
    (2, key::Control_L),
    (4, key::Alt_L),
    (8, key::Super_L),
];

#[derive(Clone, Copy)]
struct Batch {
    events: [DisplayInput; 10],
    len: usize,
}

impl Batch {
    fn new() -> Self {
        Self {
            events: [DisplayInput::Key {
                keysym: 0,
                down: false,
            }; 10],
            len: 0,
        }
    }

    fn push(&mut self, event: DisplayInput) {
        self.events[self.len] = event;
        self.len += 1;
    }

    fn key(&mut self, keysym: u32, down: bool) {
        self.push(DisplayInput::Key { keysym, down });
    }
}

enum Command {
    Input(DisplayGeometry, Batch),
    Release,
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    closed: bool,
}

#[derive(Default)]
struct Lane {
    queue: Mutex<Queue>,
    ready: Condvar,
}

pub(super) struct Input {
    pub(super) target: DisplayTarget,
    lane: Arc<Lane>,
    held: HashMap<String, u32>,
    buttons: u8,
    point: (u16, u16),
}

impl Input {
    pub(super) fn start(
        endpoint: Endpoint,
        target: DisplayTarget,
        revision: u64,
        report_release: impl Fn(anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        let lane = Arc::new(Lane::default());
        let worker = lane.clone();
        let origin = target.clone();
        std::thread::Builder::new()
            .name("graphical-input".into())
            .spawn(move || {
                let request = |action| {
                    endpoint.display_request(DisplayRequest {
                        target: origin.clone(),
                        action,
                    })
                };
                let release = || match request(DisplayAction::Release {
                    control_revision: revision,
                }) {
                    Ok(DisplayResponse::Applied {}) => true,
                    Ok(_) => {
                        report_release(anyhow::anyhow!("missing graphical release receipt"));
                        false
                    }
                    Err(error) => {
                        report_release(error);
                        false
                    }
                };
                let mut dirty = false;
                loop {
                    let command = {
                        let mut queue = worker.queue.lock().unwrap();
                        while queue.commands.is_empty() && !queue.closed {
                            queue = worker.ready.wait(queue).unwrap();
                        }
                        queue.commands.pop_front()
                    };
                    match command {
                        Some(Command::Input(geometry, batch)) => {
                            dirty = true;
                            if batch.events[..batch.len].iter().any(|&input| {
                                request(DisplayAction::Input {
                                    control_revision: revision,
                                    geometry,
                                    input,
                                })
                                .is_err()
                            }) {
                                let mut queue = worker.queue.lock().unwrap();
                                queue.closed = true;
                                queue.commands.clear();
                                break;
                            }
                        }
                        Some(Command::Release) => {
                            if dirty && !release() {
                                let mut queue = worker.queue.lock().unwrap();
                                queue.closed = true;
                                queue.commands.clear();
                                return;
                            }
                            dirty = false;
                        }
                        None => break,
                    }
                }
                if dirty {
                    let _ = release();
                }
            })?;
        Ok(Self {
            target,
            lane,
            held: HashMap::new(),
            buttons: 0,
            point: (0, 0),
        })
    }

    fn send(&self, geometry: DisplayGeometry, batch: Batch) -> Result<()> {
        let mut queue = self.lane.queue.lock().unwrap();
        if queue.closed {
            bail!("graphical input lane closed; take control again");
        }
        if queue.commands.len() >= MAX_QUEUE {
            bail!("graphical input queue full");
        }
        queue.commands.push_back(Command::Input(geometry, batch));
        self.lane.ready.notify_one();
        Ok(())
    }

    pub(super) fn release(&mut self) {
        let mut queue = self.lane.queue.lock().unwrap();
        if !queue.closed {
            queue.commands.clear();
            queue.commands.push_back(Command::Release);
            self.lane.ready.notify_one();
        }
        self.held.clear();
        self.buttons = 0;
    }

    pub(super) fn active_gesture(&self) -> bool {
        self.buttons != 0 || !self.held.is_empty()
    }

    pub(super) fn pointer_held(&self) -> bool {
        self.buttons != 0
    }

    pub(super) fn key(
        &mut self,
        geometry: DisplayGeometry,
        event: &KeyEvent,
        enhanced: bool,
    ) -> Result<()> {
        let mut batch = Batch::new();
        let held = self.held.get(&event.key).copied();
        if event.action == KeyAction::Release {
            if let Some(keysym) = held {
                batch.key(keysym, false);
                self.send(geometry, batch)?;
                self.held.remove(&event.key);
            }
            return Ok(());
        }
        if enhanced && event.action == KeyAction::Repeat && held.is_none() {
            return Ok(());
        }
        let Some(keysym) = held.or_else(|| keysym(event)) else {
            return Ok(());
        };
        if !enhanced {
            for (mask, modifier) in MODIFIERS {
                if event.modifiers & mask != 0 && modifier != keysym {
                    batch.key(modifier, true);
                }
            }
        } else if held.is_none() && self.held.len() >= MAX_HELD_KEYS {
            bail!("too many held graphical keys");
        }
        batch.key(keysym, true);
        if !enhanced {
            batch.key(keysym, false);
            for (mask, modifier) in MODIFIERS.into_iter().rev() {
                if event.modifiers & mask != 0 && modifier != keysym {
                    batch.key(modifier, false);
                }
            }
        }
        self.send(geometry, batch)?;
        if enhanced && held.is_none() {
            self.held.insert(event.key.clone(), keysym);
        }
        Ok(())
    }

    pub(super) fn pointer(
        &mut self,
        geometry: DisplayGeometry,
        point: Option<(u32, u32)>,
        button: MouseButton,
        action: MouseAction,
    ) -> Result<()> {
        let (bit, wheel) = match button {
            MouseButton::Left => (1, false),
            MouseButton::Middle => (2, false),
            MouseButton::Right => (4, false),
            MouseButton::WheelUp => (8, true),
            MouseButton::WheelDown => (16, true),
            MouseButton::WheelLeft => (32, true),
            MouseButton::WheelRight => (64, true),
            _ => (0, false),
        };
        let (x, y) = match point {
            Some((x, y)) => (u16::try_from(x)?, u16::try_from(y)?),
            None if action == MouseAction::Release && !wheel && self.buttons & bit != 0 => {
                self.point
            }
            None => return Ok(()),
        };
        let pointer = |buttons| DisplayInput::Pointer { x, y, buttons };
        let mut batch = Batch::new();
        let buttons = match action {
            MouseAction::Press if wheel => {
                batch.push(pointer(self.buttons | bit));
                self.buttons
            }
            MouseAction::Press => self.buttons | bit,
            MouseAction::Release if self.buttons & bit != 0 => self.buttons & !bit,
            MouseAction::Release => return Ok(()),
            _ => self.buttons,
        };
        batch.push(pointer(buttons));
        self.send(geometry, batch)?;
        self.buttons = buttons;
        self.point = (x, y);
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let mut queue = self.lane.queue.lock().unwrap();
        queue.closed = true;
        queue.commands.clear();
        self.lane.ready.notify_one();
    }
}

fn keysym(event: &KeyEvent) -> Option<u32> {
    let symbol = match event.key.as_str() {
        "Escape" => key::Escape,
        "Enter" => key::Return,
        "Tab" => key::Tab,
        "Backspace" => key::BackSpace,
        "Delete" => key::Delete,
        "Insert" => key::Insert,
        "ArrowUp" => key::Up,
        "ArrowDown" => key::Down,
        "ArrowLeft" => key::Left,
        "ArrowRight" => key::Right,
        "PageUp" => key::Prior,
        "PageDown" => key::Next,
        "Home" => key::Home,
        "End" => key::End,
        "ShiftLeft" => key::Shift_L,
        "ShiftRight" => key::Shift_R,
        "ControlLeft" => key::Control_L,
        "ControlRight" => key::Control_R,
        "AltLeft" => key::Alt_L,
        "AltRight" => key::Alt_R,
        "SuperLeft" => key::Super_L,
        "SuperRight" => key::Super_R,
        "NumpadEnter" => key::KP_Enter,
        "NumpadAdd" => key::KP_Add,
        "NumpadSubtract" => key::KP_Subtract,
        "NumpadMultiply" => key::KP_Multiply,
        "NumpadDivide" => key::KP_Divide,
        "NumpadDecimal" => key::KP_Decimal,
        name if name.starts_with('F') => {
            let n = name[1..]
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=35).contains(n));
            if let Some(n) = n {
                return Some(key::F1 + n - 1);
            }
            return text_keysym(event);
        }
        name if name.len() == 7
            && name.starts_with("Numpad")
            && name.as_bytes()[6].is_ascii_digit() =>
        {
            key::KP_0 + u32::from(name.as_bytes()[6] - b'0')
        }
        _ => return text_keysym(event),
    };
    Some(symbol)
}

fn text_keysym(event: &KeyEvent) -> Option<u32> {
    let mut chars = event.text.chars();
    let text = chars
        .next()
        .filter(|c| !c.is_control() && chars.next().is_none());
    let ch =
        text.or_else(|| char::from_u32(event.unshifted_codepoint).filter(|c| !c.is_control()))?;
    Some(Keysym::from_char(ch).raw())
}
