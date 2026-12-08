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

pub(super) fn modifier_index(key: &str) -> Option<usize> {
    Some(match key {
        "ShiftLeft" => 0,
        "ShiftRight" => 1,
        "ControlLeft" => 2,
        "ControlRight" => 3,
        "AltLeft" => 4,
        "AltRight" => 5,
        "SuperLeft" => 6,
        "SuperRight" => 7,
        _ => return None,
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct PointerModifiers {
    physical: u8,
    synthetic: u8,
}

impl PointerModifiers {
    pub(super) fn from_report(sides: u8, classes: u8) -> Self {
        // SGR mouse reports omit Super, but enhanced keys can attest it.
        let mut physical = sides & 0xc0;
        let mut synthetic = 0;
        for class in 0..4 {
            if classes & (1 << class) != 0 {
                let pair = sides & (3 << (class * 2));
                if pair == 0 {
                    // This keysym represents a reported class, not a physical side.
                    synthetic |= 1 << (class * 2);
                } else {
                    physical |= pair;
                }
            }
        }
        Self {
            physical,
            synthetic,
        }
    }
}

#[derive(Clone, Copy)]
struct Batch {
    events: [DisplayInput; 10],
    len: usize,
    prefix: DisplayModifiers,
}

impl Batch {
    fn new() -> Self {
        Self {
            events: [DisplayInput::Key {
                keysym: 0,
                down: false,
            }; 10],
            len: 0,
            prefix: DisplayModifiers::default(),
        }
    }

    fn push(&mut self, event: DisplayInput) {
        self.events[self.len] = event;
        self.len += 1;
    }

    fn key(&mut self, keysym: u32, down: bool) {
        self.push(DisplayInput::Key { keysym, down });
    }

    fn modifiers(&mut self, bits: u8) {
        self.prefix = DisplayModifiers::from_bits(bits);
        for press in self.prefix.presses() {
            self.push(press);
        }
    }

    fn release_modifiers(&mut self, bits: u8) {
        if bits == 0 {
            return;
        }
        for (index, keysym) in DisplayModifiers::KEYSYMS.into_iter().enumerate().rev() {
            if bits & (1 << index) != 0 {
                self.key(keysym, false);
            }
        }
    }

    fn focusing(&self, geometry: DisplayGeometry) -> (DisplayAction, usize) {
        let first = self.prefix.bits().count_ones() as usize;
        let input = self.events[first];
        let action = if first == 0 {
            DisplayAction::Focus {
                geometry: Some(geometry),
                input: Some(input),
            }
        } else {
            DisplayAction::ModifiedFocus {
                geometry,
                modifiers: self.prefix,
                input,
            }
        };
        (action, first + 1)
    }

    fn prepare(&mut self, wheel_notch: bool) {
        if wheel_notch {
            return;
        }
        for i in 0..self.len {
            if let DisplayInput::Wheel {
                x,
                y,
                direction,
                buttons,
            } = self.events[i]
            {
                self.events.copy_within(i + 1..self.len, i + 2);
                self.events[i] = DisplayInput::Pointer {
                    x,
                    y,
                    buttons: buttons | direction.button_mask(),
                };
                self.events[i + 1] = DisplayInput::Pointer { x, y, buttons };
                self.len += 1;
                break;
            }
        }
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
    revision: u64,
    error: Option<(u64, anyhow::Error)>,
    focus_geometry: Option<DisplayGeometry>,
}

#[derive(Default)]
struct Lane {
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Lane {
    fn run(
        &self,
        wheel_notch: impl Fn() -> bool,
        request: impl Fn(
            &DisplayTarget,
            DisplayAction,
            &dyn Fn() -> bool,
        ) -> Result<Option<DisplayResponse>>,
        wake: impl Fn(Option<anyhow::Error>),
    ) {
        let release = |target: &DisplayTarget, revision| match request(
            target,
            DisplayAction::Release {
                control_revision: revision,
            },
            &|| true,
        ) {
            Ok(Some(DisplayResponse::Applied {})) => {}
            Ok(_) => wake(Some(anyhow::anyhow!("missing graphical release receipt"))),
            Err(error) => wake(Some(error)),
        };
        let mut active: Option<(Arc<DisplayTarget>, u64)> = None;
        loop {
            let (command, revision) = {
                let mut queue = self.queue.lock().unwrap();
                while queue.commands.is_empty() && !queue.closed {
                    queue = self.ready.wait(queue).unwrap();
                }
                (queue.commands.pop_front(), queue.revision)
            };
            let current = || {
                let queue = self.queue.lock().unwrap();
                !queue.closed && queue.revision == revision
            };
            let send = |target, control_revision, geometry, events: &[DisplayInput]| {
                for &input in events {
                    if !current()
                        || request(
                            target,
                            DisplayAction::Input {
                                control_revision,
                                geometry,
                                input,
                            },
                            &current,
                        )?
                        .is_none()
                    {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            let result = match command {
                Some(Command::Focus(target, mut events)) => (|| {
                    if active.as_ref().is_some_and(|(old, _)| old != &target) {
                        let (old, fence) = active.take().unwrap();
                        release(&old, fence);
                    }
                    if let Some((_, batch)) = &mut events {
                        batch.prepare(wheel_notch());
                    }
                    let (action, first_tail) = events.as_ref().map_or(
                        (
                            DisplayAction::Focus {
                                geometry: None,
                                input: None,
                            },
                            0,
                        ),
                        |(geometry, events)| events.focusing(*geometry),
                    );
                    if !current() {
                        return Ok(());
                    }
                    let Some(response) = request(&target, action, &current)? else {
                        return Ok(());
                    };
                    let DisplayResponse::Control { control } = response else {
                        bail!("missing graphical focus receipt");
                    };
                    active = Some((Arc::clone(&target), control.revision));
                    if let Some((geometry, batch)) = events {
                        send(
                            &target,
                            control.revision,
                            geometry,
                            &batch.events[first_tail..batch.len],
                        )?;
                    } else {
                        let mut queue = self.queue.lock().unwrap();
                        if !queue.closed && queue.revision == revision {
                            queue.focus_geometry = control.geometry;
                            drop(queue);
                            wake(None);
                        }
                    }
                    Ok(())
                })(),
                Some(Command::Input(geometry, mut batch)) => {
                    batch.prepare(wheel_notch());
                    active.as_ref().map_or(Ok(()), |(target, fence)| {
                        send(target, *fence, geometry, &batch.events[..batch.len])
                    })
                }
                Some(Command::Release) => {
                    if let Some((target, fence)) = active.take() {
                        release(&target, fence);
                    }
                    Ok(())
                }
                None => break,
            };
            if let Err(error) = result {
                {
                    let mut queue = self.queue.lock().unwrap();
                    if queue.revision == revision {
                        queue.commands.clear();
                        queue.focus_geometry = None;
                    }
                    queue.error = Some((revision, error));
                }
                wake(None);
                if let Some((target, fence)) = active.take() {
                    release(&target, fence);
                }
            }
        }
        if let Some((target, fence)) = active {
            release(&target, fence);
        }
    }
}

pub(super) struct Input {
    pub(super) target: Arc<DisplayTarget>,
    lane: Arc<Lane>,
    held: HashMap<String, u32>,
    pointer_modifiers: u8,
    modifier_sent: u8,
    buttons: u8,
    point: (u16, u16),
    bare_focus: bool,
}

impl Input {
    pub(super) fn start(
        endpoint: Endpoint,
        target: DisplayTarget,
        wake: impl Fn(Option<anyhow::Error>) + Send + 'static,
    ) -> Result<Self> {
        let lane = Arc::new(Lane::default());
        let worker = lane.clone();
        std::thread::Builder::new()
            .name("graphical-input".into())
            .spawn(move || {
                worker.run(
                    || endpoint.supports_wheel_notch(),
                    |target, action, admit| {
                        endpoint.display_request_if(
                            DisplayRequest {
                                target: target.clone(),
                                action,
                            },
                            admit,
                        )
                    },
                    wake,
                );
            })?;
        Ok(Self {
            target: Arc::new(target),
            lane,
            held: HashMap::new(),
            pointer_modifiers: 0,
            modifier_sent: 0,
            buttons: 0,
            point: (0, 0),
            bare_focus: false,
        })
    }

    pub(super) fn select(&mut self, target: DisplayTarget) {
        if *self.target != target {
            self.release();
            self.target = Arc::new(target);
        }
    }

    pub(super) fn take_error(&mut self) -> Option<anyhow::Error> {
        let (current, error) = {
            let mut queue = self.lane.queue.lock().unwrap();
            let (revision, error) = queue.error.take()?;
            (revision == queue.revision, error)
        };
        if current {
            self.clear_gesture();
        }
        Some(error)
    }

    pub(super) fn has_bare_focus(&self) -> bool {
        self.bare_focus
    }

    pub(super) fn focus_geometry(&self) -> Option<DisplayGeometry> {
        self.lane.queue.lock().unwrap().focus_geometry
    }

    pub(super) fn settle_focus_geometry(&self) {
        self.lane.queue.lock().unwrap().focus_geometry = None;
    }

    pub(super) fn focus(&mut self) -> Result<()> {
        self.release();
        self.send(Command::Focus(self.target.clone(), None))?;
        self.bare_focus = true;
        Ok(())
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
        if queue
            .error
            .as_ref()
            .is_some_and(|(revision, _)| *revision == queue.revision)
        {
            bail!("graphical input gesture was rejected");
        }
        if queue.commands.len() >= MAX_QUEUE {
            bail!("graphical input queue full");
        }
        queue.commands.push_back(command);
        self.lane.ready.notify_one();
        Ok(())
    }

    pub(super) fn release(&mut self) {
        {
            let mut queue = self.lane.queue.lock().unwrap();
            if !queue.closed {
                queue.revision = queue.revision.wrapping_add(1);
                queue.focus_geometry = None;
                queue.commands.clear();
                queue.commands.push_back(Command::Release);
                self.lane.ready.notify_one();
            }
        }
        self.clear_gesture();
    }

    fn clear_gesture(&mut self) {
        self.bare_focus = false;
        self.held.clear();
        self.pointer_modifiers = 0;
        self.modifier_sent = 0;
        self.buttons = 0;
    }

    pub(super) fn active_gesture(&self) -> bool {
        self.buttons != 0 || !self.held.is_empty() || self.modifier_sent != 0
    }

    pub(super) fn pointer_held(&self) -> bool {
        self.buttons != 0
    }

    pub(super) fn key(
        &mut self,
        geometry: DisplayGeometry,
        event: &KeyEvent,
        enhanced: bool,
        physical_modifiers: u8,
    ) -> Result<()> {
        let mut batch = Batch::new();
        if enhanced && let Some(index) = modifier_index(&event.key) {
            let bit = 1 << index;
            if event.action == KeyAction::Release
                && self.modifier_sent & bit != 0
                && self.pointer_modifiers & bit == 0
            {
                batch.key(DisplayModifiers::KEYSYMS[index], false);
                self.send_events(geometry, batch, false)?;
                self.modifier_sent &= !bit;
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
            let mut prefix = 0;
            for (index, (mask, modifier)) in MODIFIERS.into_iter().enumerate() {
                if event.modifiers & mask != 0 && modifier != keysym {
                    prefix |= 1 << (2 * index);
                }
            }
            batch.modifiers(prefix);
        } else if held.is_none() && self.held.len() >= MAX_HELD_KEYS {
            bail!("too many held graphical keys");
        }
        if enhanced && event.action == KeyAction::Press {
            batch.modifiers(physical_modifiers & !self.modifier_sent);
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
            self.modifier_sent |= physical_modifiers;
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
        modifiers: PointerModifiers,
    ) -> Result<()> {
        let (bit, wheel) = match button {
            MouseButton::Left => (1, None),
            MouseButton::Middle => (2, None),
            MouseButton::Right => (4, None),
            MouseButton::WheelUp => (0, Some(DisplayWheelDirection::Up)),
            MouseButton::WheelDown => (0, Some(DisplayWheelDirection::Down)),
            MouseButton::WheelLeft => (0, Some(DisplayWheelDirection::Left)),
            MouseButton::WheelRight => (0, Some(DisplayWheelDirection::Right)),
            _ => (0, None),
        };
        if action == MouseAction::Press && bit == 0 && wheel.is_none() {
            return Ok(());
        }
        let (x, y) = match point {
            Some((x, y)) => (u16::try_from(x)?, u16::try_from(y)?),
            None if action == MouseAction::Release && self.buttons & bit != 0 => self.point,
            None => return Ok(()),
        };
        let pointer = |buttons| DisplayInput::Pointer { x, y, buttons };
        let mut batch = Batch::new();
        let acquire = action == MouseAction::Press && !self.active_gesture();
        let (pressed, synthetic) = if action == MouseAction::Press {
            let synthetic = modifiers.synthetic & !self.modifier_sent;
            let pressed = (modifiers.physical | synthetic) & !self.modifier_sent;
            batch.modifiers(pressed);
            (pressed, synthetic)
        } else {
            (0, 0)
        };
        let buttons = if let (MouseAction::Press, Some(direction)) = (action, wheel) {
            batch.push(DisplayInput::Wheel {
                x,
                y,
                direction,
                buttons: self.buttons,
            });
            self.buttons
        } else {
            let buttons = match action {
                MouseAction::Press => self.buttons | bit,
                MouseAction::Release if self.buttons & bit != 0 => self.buttons & !bit,
                MouseAction::Release => return Ok(()),
                _ => self.buttons,
            };
            batch.push(pointer(buttons));
            buttons
        };
        let released = if wheel.is_some() {
            synthetic
        } else if buttons == 0 {
            self.pointer_modifiers
        } else {
            0
        };
        batch.release_modifiers(released);
        self.send_events(geometry, batch, acquire)?;
        self.modifier_sent = (self.modifier_sent | pressed) & !released;
        self.pointer_modifiers = (self.pointer_modifiers | synthetic) & !released;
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
        name => {
            return modifier_index(name)
                .map(|index| DisplayModifiers::KEYSYMS[index])
                .or_else(|| text_keysym(event));
        }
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

#[cfg(test)]
#[path = "graphical_input/tests.rs"]
mod tests;
