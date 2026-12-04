use anyhow::Result;
use bkpr_foreground_transport::{
    PaneInput, PaneInputOutcome, PaneInputReceiver, PaneInputSender, PaneInputSubmitError,
    pane_input_channel,
};
use bkpr_mobile_preview::ForegroundPane;
use slint::{ComponentHandle, Weak};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tokio::sync::{mpsc, oneshot, watch};

const MAX_PENDING_WRITES: usize = 32;
const UNKNOWN: &str = "Input delivery is unknown. Nothing was retried.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Enabling,
    On,
    Disabling,
}

#[derive(Clone, Copy)]
enum Kind {
    Enable,
    Disable,
    Write,
}

type Receipt = (Kind, oneshot::Receiver<PaneInputOutcome>);

pub(super) struct Input {
    state: Rc<State>,
    transport: PaneInputSender,
    receipts: RefCell<Option<mpsc::UnboundedSender<Receipt>>>,
    drained: RefCell<Option<slint::JoinHandle<()>>>,
}

struct State {
    view: Weak<ForegroundPane>,
    generation: Rc<Cell<u64>>,
    current: u64,
    foreground: Cell<bool>,
    running: Cell<bool>,
    retired: Cell<bool>,
    mode: Cell<Mode>,
    pending: Cell<usize>,
    notice: Cell<&'static str>,
}

impl Input {
    pub(super) fn new(
        view: &ForegroundPane,
        generation: Rc<Cell<u64>>,
        foreground: bool,
    ) -> Result<(Self, PaneInputReceiver)> {
        let state = Rc::new(State::new(view.as_weak(), generation, foreground));
        state.publish();
        let (transport, commands) = pane_input_channel();
        // The event thread admits at most MAX_PENDING_WRITES writes plus one
        // enable and one disable at any time. Disable always has room to fence.
        let (receipts, mut replies) = mpsc::unbounded_channel::<Receipt>();
        let receipt_state = state.clone();
        let drained = slint::spawn_local(async move {
            while let Some((kind, receipt)) = replies.recv().await {
                receipt_state.completed(kind, receipt.await.unwrap_or(PaneInputOutcome::Canceled));
            }
        })?;
        Ok((
            Self {
                state,
                transport,
                receipts: RefCell::new(Some(receipts)),
                drained: RefCell::new(Some(drained)),
            },
            commands,
        ))
    }

    pub(super) fn running(&self) -> watch::Receiver<bool> {
        self.transport.running()
    }

    pub(super) fn set_running(&self, running: bool) {
        if self.state.running.replace(running) != running {
            if !running {
                self.state.mode.set(Mode::Off);
            }
            self.state.publish();
        }
    }

    pub(super) fn set_foreground(&self, foreground: bool) {
        if self.state.foreground.replace(foreground) != foreground {
            if !foreground {
                self.disable();
            }
            self.state.publish();
        }
    }

    pub(super) fn toggle(&self, enable: bool) {
        if enable {
            if !self.state.can_enable() {
                return;
            }
            self.state.notice.set("");
            match self.submit(Kind::Enable, PaneInput::Enable) {
                Ok(()) => self.state.mode.set(Mode::Enabling),
                Err(error) => self.submit_failed(error),
            }
            self.state.publish();
        } else {
            self.disable();
        }
    }

    pub(super) fn write(&self, command: PaneInput) {
        if self.state.mode.get() != Mode::On || !self.state.can_write() {
            return;
        }
        if self.state.pending.get() == MAX_PENDING_WRITES {
            self.submit_failed(PaneInputSubmitError::Full);
            self.disable();
            return;
        }
        match self.submit(Kind::Write, command) {
            Ok(()) => self.state.pending.set(self.state.pending.get() + 1),
            Err(error) => {
                self.submit_failed(error);
                self.disable();
            }
        }
    }

    fn disable(&self) {
        if !matches!(self.state.mode.get(), Mode::On | Mode::Enabling) {
            return;
        }
        match self.submit(Kind::Disable, PaneInput::Disable) {
            Ok(()) => self.state.mode.set(Mode::Disabling),
            Err(error) => {
                self.state.mode.set(Mode::Off);
                self.submit_failed(error);
            }
        }
        self.state.publish();
    }

    fn submit(&self, kind: Kind, command: PaneInput) -> Result<(), PaneInputSubmitError> {
        let receipts = self.receipts.borrow();
        let receipts = receipts
            .as_ref()
            .filter(|queue| !queue.is_closed())
            .ok_or(PaneInputSubmitError::Closed)?;
        // Only this event-thread task can submit or close the receipt reader.
        receipts
            .send((kind, self.transport.try_send(command)?))
            .map_err(|_| PaneInputSubmitError::Closed)
    }

    fn submit_failed(&self, error: PaneInputSubmitError) {
        let notice = match error {
            PaneInputSubmitError::Full => "Input queue is full. This key was not sent.",
            PaneInputSubmitError::Closed => {
                self.state.running.set(false);
                "Input connection closed."
            }
            PaneInputSubmitError::NotReady => "This pane no longer accepts input.",
            PaneInputSubmitError::InvalidText => "This text could not be sent to the pane.",
        };
        self.state.set_notice(notice);
    }

    pub(super) fn retire(&self) {
        if self.state.retired.replace(true) {
            return;
        }
        self.disable();
        self.receipts.borrow_mut().take();
        self.state.publish();
    }

    pub(super) fn drained(&self) -> Option<slint::JoinHandle<()>> {
        self.drained.borrow_mut().take()
    }
}

impl State {
    fn new(view: Weak<ForegroundPane>, generation: Rc<Cell<u64>>, foreground: bool) -> Self {
        let current = generation.get().wrapping_add(1);
        generation.set(current);
        Self {
            view,
            generation,
            current,
            foreground: Cell::new(foreground),
            running: Cell::new(false),
            retired: Cell::new(false),
            mode: Cell::new(Mode::Off),
            pending: Cell::new(0),
            notice: Cell::new(""),
        }
    }

    fn can_write(&self) -> bool {
        !self.retired.get() && self.running.get() && self.foreground.get()
    }

    fn can_enable(&self) -> bool {
        self.can_write() && self.mode.get() == Mode::Off && self.pending.get() == 0
    }

    fn publish(&self) {
        if self.generation.get() != self.current {
            return;
        }
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let enabled = self.can_write() && self.mode.get() == Mode::On;
        view.set_terminal_input_available(enabled || self.can_enable());
        view.set_terminal_input_enabled(enabled);
        let status = match (self.notice.get(), self.mode.get(), self.retired.get()) {
            ("", Mode::Enabling, false) => "Enabling input…",
            ("", Mode::Disabling, false) => "Disabling input…",
            (notice, _, _) => notice,
        };
        view.set_terminal_input_status(status.into());
    }

    fn set_notice(&self, notice: &'static str) {
        if self.notice.get() != UNKNOWN {
            self.notice.set(notice);
        }
    }

    fn completed(&self, kind: Kind, outcome: PaneInputOutcome) {
        use PaneInputOutcome::{Accepted, Canceled, Enabled, Rejected, Unknown};
        if matches!(outcome, Unknown) {
            self.running.set(false);
        }
        match kind {
            Kind::Enable => {
                if self.mode.get() == Mode::Enabling {
                    self.mode.set(if matches!(outcome, Enabled) {
                        Mode::On
                    } else {
                        Mode::Off
                    });
                }
                match outcome {
                    Rejected => self.set_notice("The pane did not grant input."),
                    Unknown => self.set_notice("Could not confirm the input grant."),
                    _ => (),
                }
            }
            Kind::Disable => {
                self.mode.set(Mode::Off);
                if matches!(outcome, Unknown | Rejected) {
                    self.set_notice("Could not confirm that input was disabled.");
                }
            }
            Kind::Write => {
                self.pending.set(self.pending.get() - 1);
                if matches!(outcome, Accepted) {
                    return;
                }
                if self.mode.get() == Mode::On {
                    self.mode.set(Mode::Off);
                }
                match outcome {
                    Rejected => self.set_notice("Input was rejected. Unsent keys were discarded."),
                    Unknown => self.notice.set(UNKNOWN),
                    Canceled
                        if self.notice.get().is_empty() && self.mode.get() != Mode::Disabling =>
                    {
                        self.set_notice("Unsent keys were discarded.");
                    }
                    _ => (),
                }
            }
        }
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden() -> State {
        State::new(Weak::default(), Rc::new(Cell::new(0)), false)
    }

    #[test]
    fn late_grant_cannot_restore_input_after_focus_revocation() {
        let state = hidden();
        state.running.set(true);
        assert!(!state.can_enable());
        state.foreground.set(true);
        assert!(state.can_enable());
        state.mode.set(Mode::Enabling);

        state.foreground.set(false);
        state.mode.set(Mode::Disabling);
        state.completed(Kind::Enable, PaneInputOutcome::Enabled);
        assert_eq!(state.mode.get(), Mode::Disabling);
        assert!(!state.can_write());

        state.completed(Kind::Disable, PaneInputOutcome::Disabled);
        state.foreground.set(true);
        assert_eq!(state.mode.get(), Mode::Off);
        assert!(state.can_enable());
    }

    #[test]
    fn unknown_write_retires_input_even_after_old_receipts_are_drained() {
        let state = hidden();
        state.foreground.set(true);
        state.running.set(true);
        state.mode.set(Mode::On);
        state.pending.set(2);
        state.completed(Kind::Write, PaneInputOutcome::Unknown);
        assert_eq!(state.mode.get(), Mode::Off);
        assert!(!state.can_enable());

        state.completed(Kind::Write, PaneInputOutcome::Canceled);
        assert_eq!(state.notice.get(), UNKNOWN);
        assert!(!state.can_enable());
    }
}
