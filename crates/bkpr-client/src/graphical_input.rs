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
const NATIVE_MODIFIERS: [u32; 8] = [
    key::Shift_L,
    key::Shift_R,
    key::Control_L,
    key::Control_R,
    key::Alt_L,
    key::Alt_R,
    key::Super_L,
    key::Super_R,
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
    Focus(Arc<DisplayTarget>, Option<(DisplayGeometry, Batch)>),
    Input(DisplayGeometry, Batch),
    Release,
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    closed: bool,
    error: Option<anyhow::Error>,
}

#[derive(Default)]
struct Lane {
    queue: Mutex<Queue>,
    ready: Condvar,
}

pub(super) struct Input {
    pub(super) target: Arc<DisplayTarget>,
    lane: Arc<Lane>,
    held: HashMap<String, u32>,
    modifier_down: u8,
    modifier_sent: u8,
    buttons: u8,
    point: (u16, u16),
}

impl Input {
    pub(super) fn start(
        endpoint: Endpoint,
        target: DisplayTarget,
        report_release: impl Fn(anyhow::Error) + Send + 'static,
    ) -> Result<Self> {
        let lane = Arc::new(Lane::default());
        let worker = lane.clone();
        std::thread::Builder::new()
            .name("graphical-input".into())
            .spawn(move || {
                let request = |target: &DisplayTarget, action| {
                    endpoint.display_request(DisplayRequest {
                        target: target.clone(),
                        action,
                    })
                };
                let release = |target: &DisplayTarget, revision| match request(
                    target,
                    DisplayAction::Release {
                        control_revision: revision,
                    },
                ) {
                    Ok(DisplayResponse::Applied {}) => {}
                    Ok(_) => report_release(anyhow::anyhow!("missing graphical release receipt")),
                    Err(error) => report_release(error),
                };
                let mut active: Option<(Arc<DisplayTarget>, u64)> = None;
                loop {
                    let command = {
                        let mut queue = worker.queue.lock().unwrap();
                        while queue.commands.is_empty() && !queue.closed {
                            queue = worker.ready.wait(queue).unwrap();
                        }
                        queue.commands.pop_front()
                    };
                    let result = match command {
                        Some(Command::Focus(target, events)) => (|| {
                            if let Some((old_target, revision)) = active.take()
                                && old_target != target
                            {
                                release(&old_target, revision);
                            }
                            let response = request(
                                &target,
                                DisplayAction::Focus {
                                    geometry: events.map(|(geometry, _)| geometry),
                                    input: events.map(|(_, batch)| batch.events[0]),
                                },
                            )?;
                            let DisplayResponse::Control { control } = response else {
                                bail!("missing graphical focus receipt");
                            };
                            active = Some((target, control.revision));
                            if let Some((geometry, batch)) = events
                                && let Some((target, control_revision)) = &active
                            {
                                for &input in &batch.events[1..batch.len] {
                                    request(
                                        target,
                                        DisplayAction::Input {
                                            control_revision: *control_revision,
                                            geometry,
                                            input,
                                        },
                                    )?;
                                }
                            }
                            Ok(())
                        })(),
                        Some(Command::Input(geometry, batch)) => (|| {
                            if let Some((target, control_revision)) = &active {
                                for &input in &batch.events[..batch.len] {
                                    request(
                                        target,
                                        DisplayAction::Input {
                                            control_revision: *control_revision,
                                            geometry,
                                            input,
                                        },
                                    )?;
                                }
                            }
                            Ok(())
                        })(),
                        Some(Command::Release) => {
                            if let Some((target, revision)) = active.take() {
                                release(&target, revision);
                            }
                            Ok(())
                        }
                        None => break,
                    };
                    if let Err(error) = result {
                        if let Some((target, revision)) = active.take() {
                            release(&target, revision);
                        }
                        worker.queue.lock().unwrap().error = Some(error);
                    }
                }
                if let Some((target, revision)) = active {
                    release(&target, revision);
                }
            })?;
        Ok(Self {
            target: Arc::new(target),
            lane,
            held: HashMap::new(),
            modifier_down: 0,
            modifier_sent: 0,
            buttons: 0,
            point: (0, 0),
        })
    }

    pub(super) fn select(&mut self, target: DisplayTarget) {
        if *self.target != target {
            self.release();
            self.target = Arc::new(target);
        }
    }

    pub(super) fn take_error(&self) -> Option<anyhow::Error> {
        self.lane.queue.lock().unwrap().error.take()
    }

    pub(super) fn focus(&mut self) -> Result<()> {
        self.release();
        self.send(Command::Focus(self.target.clone(), None))
    }

    fn send_events(&self, geometry: DisplayGeometry, batch: Batch, acquire: bool) -> Result<()> {
        self.send(if acquire {
            Command::Focus(self.target.clone(), Some((geometry, batch)))
        } else {
            Command::Input(geometry, batch)
        })
    }

    fn send(&self, command: Command) -> Result<()> {
        let mut queue = self.lane.queue.lock().unwrap();
        if queue.closed {
            bail!("graphical input lane closed");
        }
        if queue.commands.len() >= MAX_QUEUE {
            bail!("graphical input queue full");
        }
        queue.commands.push_back(command);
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
        self.modifier_down = 0;
        self.modifier_sent = 0;
        self.buttons = 0;
    }

    pub(super) fn active_gesture(&self) -> bool {
        self.buttons != 0 || !self.held.is_empty()
    }

    pub(super) fn pointer_held(&self) -> bool {
        self.buttons != 0
    }

    fn append_modifiers(&self, batch: &mut Batch, acquire: bool) {
        let pending = self.modifier_down & !if acquire { 0 } else { self.modifier_sent };
        for (index, keysym) in NATIVE_MODIFIERS.into_iter().enumerate() {
            if pending & (1 << index) != 0 {
                batch.key(keysym, true);
            }
        }
    }

    pub(super) fn key(
        &mut self,
        geometry: DisplayGeometry,
        event: &KeyEvent,
        enhanced: bool,
    ) -> Result<()> {
        let mut batch = Batch::new();
        if enhanced
            && let Some(symbol) = keysym(event)
            && let Some(index) = NATIVE_MODIFIERS
                .iter()
                .position(|&candidate| candidate == symbol)
        {
            let bit = 1u8 << index;
            match event.action {
                // The next non-modifier gesture decides whether this is display
                // input. A modifier could be the start of a local Ctrl-b action.
                KeyAction::Press => self.modifier_down |= bit,
                KeyAction::Release => {
                    if self.modifier_sent & bit != 0 {
                        batch.key(symbol, false);
                        self.send_events(geometry, batch, false)?;
                    }
                    self.modifier_down &= !bit;
                    self.modifier_sent &= !bit;
                }
                KeyAction::Repeat => {}
            }
            return Ok(());
        }
        let held = self.held.get(&event.key).copied();
        if event.action == KeyAction::Release {
            if let Some(keysym) = held {
                batch.key(keysym, false);
                self.send_events(geometry, batch, false)?;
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
        let acquire = event.action == KeyAction::Press && !self.active_gesture();
        if !enhanced {
            for (mask, modifier) in MODIFIERS {
                if event.modifiers & mask != 0 && modifier != keysym {
                    batch.key(modifier, true);
                }
            }
        } else if held.is_none() && self.held.len() >= MAX_HELD_KEYS {
            bail!("too many held graphical keys");
        }
        if enhanced && event.action == KeyAction::Press {
            self.append_modifiers(&mut batch, acquire);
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
        self.send_events(geometry, batch, acquire)?;
        if enhanced && event.action == KeyAction::Press {
            self.modifier_sent = self.modifier_down;
        }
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
        if action == MouseAction::Press && bit == 0 {
            return Ok(());
        }
        let (x, y) = match point {
            Some((x, y)) => (u16::try_from(x)?, u16::try_from(y)?),
            None if action == MouseAction::Release && !wheel && self.buttons & bit != 0 => {
                self.point
            }
            None => return Ok(()),
        };
        let pointer = |buttons| DisplayInput::Pointer { x, y, buttons };
        let mut batch = Batch::new();
        let acquire = action == MouseAction::Press && !self.active_gesture();
        if action == MouseAction::Press {
            self.append_modifiers(&mut batch, acquire);
        }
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
        self.send_events(geometry, batch, acquire)?;
        if action == MouseAction::Press {
            self.modifier_sent = self.modifier_down;
        }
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
