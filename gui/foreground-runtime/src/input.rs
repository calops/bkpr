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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot, watch};

const MAX_PENDING_WRITES: usize = 32;
const UNKNOWN: &str = "Input delivery is unknown. Nothing was retried.";
const ENTER_UNKNOWN: &str = "Text was queued, but Enter delivery is unknown. Nothing was retried.";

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
    Submit,
}

type Receipt = (Kind, oneshot::Receiver<PaneInputOutcome>);

pub(super) struct Input {
    state: Rc<State>,
    drained: RefCell<Option<slint::JoinHandle<()>>>,
}

struct State {
    view: Weak<ForegroundPane>,
    generation: Rc<Cell<u64>>,
    current: u64,
    foreground: Arc<AtomicBool>,
    running: Cell<bool>,
    blocked: Cell<bool>,
    retired: Cell<bool>,
    mode: Cell<Mode>,
    pending: Cell<usize>,
    submitting: Cell<bool>,
    notice: Cell<&'static str>,
    transport: PaneInputSender,
    receipts: RefCell<Option<mpsc::UnboundedSender<Receipt>>>,
}

impl Input {
    pub(super) fn new(
        view: &ForegroundPane,
        generation: Rc<Cell<u64>>,
        foreground: bool,
    ) -> Result<(Self, PaneInputReceiver)> {
        let (transport, commands) = pane_input_channel();
        // The event thread admits at most MAX_PENDING_WRITES writes plus one
        // enable and one disable at any time. Disable always has room to fence.
        let (receipts, mut replies) = mpsc::unbounded_channel::<Receipt>();
        let state = Rc::new(State::new(
            view.as_weak(),
            generation,
            foreground,
            transport,
            receipts,
        ));
        state.publish();
        let receipt_state = state.clone();
        let drained = slint::spawn_local(async move {
            while let Some((kind, receipt)) = replies.recv().await {
                receipt_state.completed(kind, receipt.await.unwrap_or(PaneInputOutcome::Canceled));
            }
        })?;
        Ok((
            Self {
                state,
                drained: RefCell::new(Some(drained)),
            },
            commands,
        ))
    }

    pub(super) fn running(&self) -> watch::Receiver<bool> {
        self.state.transport.running()
    }

    /// Share this pane's foreground revocation fence; this does not grant input or clipboard access.
    pub(super) fn foreground(&self) -> Arc<AtomicBool> {
        self.state.foreground.clone()
    }

    pub(super) fn set_running(&self, running: bool) {
        if self.state.running.replace(running) != running {
            if !running {
                self.state.disable();
            }
            self.state.reconcile();
        }
    }

    pub(super) fn set_foreground(&self, foreground: bool) {
        if self.state.foreground.swap(foreground, Ordering::AcqRel) != foreground {
            if !foreground {
                self.state.disable();
            }
            self.state.reconcile();
        }
    }

    pub(super) fn refresh_viewport(&self) {
        self.state.refresh_viewport();
    }

    pub(super) fn activate_viewport(&self) {
        if self.state.foreground.load(Ordering::Acquire) && !self.state.retired.get() {
            self.state.refresh_viewport();
            self.state.transport.activate_viewport();
        }
    }

    pub(super) fn write(&self, command: PaneInput) -> bool {
        self.state.write(command)
    }

    pub(super) fn retirement_notice(&self) -> &'static str {
        let notice = self.state.notice.get();
        if self.state.pending.get() != 0 && !matches!(notice, UNKNOWN | ENTER_UNKNOWN) {
            "Some queued input was not confirmed. Nothing was retried."
        } else {
            notice
        }
    }

    pub(super) fn retire(&self) {
        self.state.foreground.store(false, Ordering::Release);
        if self.state.retired.replace(true) {
            return;
        }
        self.state.disable();
        self.state.refresh_viewport();
        self.state.receipts.borrow_mut().take();
        self.state.publish();
    }

    pub(super) fn drained(&self) -> Option<slint::JoinHandle<()>> {
        self.drained.borrow_mut().take()
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.retire();
    }
}

impl State {
    fn refresh_viewport(&self) {
        let size = self.view.upgrade().and_then(|view| {
            let viewport = view.get_terminal_viewport();
            (self.generation.get() == self.current
                && !self.retired.get()
                && self.foreground.load(Ordering::Acquire)
                && viewport.cols > 0
                && viewport.rows > 0)
                .then_some(bkpr_foreground_transport::Size {
                    cols: viewport.cols as u16,
                    rows: viewport.rows as u16,
                    cell_width: viewport.cell_width as u32,
                    cell_height: viewport.cell_height as u32,
                })
        });
        self.transport
            .set_viewport(size)
            .expect("bounded Slint terminal viewport");
    }

    fn write(&self, command: PaneInput) -> bool {
        if self.mode.get() != Mode::On || !self.can_write() {
            if self.notice.get().is_empty() {
                self.set_notice("Input is not ready. This input was not sent.");
                self.publish();
            }
            return false;
        }
        let kind = if matches!(command, PaneInput::Submit(_)) {
            if self.submitting.get() {
                self.set_notice("A terminal submission is still pending.");
                self.publish();
                return false;
            }
            Kind::Submit
        } else {
            Kind::Write
        };
        let result = if self.pending.get() == MAX_PENDING_WRITES {
            Err(PaneInputSubmitError::Full)
        } else {
            self.submit(kind, command)
        };
        match result {
            Ok(()) => {
                self.pending.set(self.pending.get() + 1);
                if matches!(kind, Kind::Submit) {
                    self.submitting.set(true);
                }
                true
            }
            Err(error) => {
                self.submit_failed(error);
                if error == PaneInputSubmitError::Closed {
                    self.blocked.set(true);
                }
                self.publish();
                false
            }
        }
    }

    fn disable(&self) {
        if !matches!(self.mode.get(), Mode::On | Mode::Enabling) {
            return;
        }
        match self.submit(Kind::Disable, PaneInput::Disable) {
            Ok(()) => self.mode.set(Mode::Disabling),
            Err(_) => {
                self.mode.set(Mode::Off);
                self.blocked.set(true);
            }
        }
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
            PaneInputSubmitError::Full => "Input queue is full. This input was not sent.",
            PaneInputSubmitError::Closed => "Input connection closed. This input was not sent.",
            PaneInputSubmitError::NotReady => "Input is not ready. This input was not sent.",
            PaneInputSubmitError::InvalidText => "This text could not be sent to the pane.",
        };
        self.set_notice(notice);
    }

    fn reconcile(&self) {
        self.refresh_viewport();
        if self.can_enable() {
            match self.submit(Kind::Enable, PaneInput::Enable) {
                Ok(()) => self.mode.set(Mode::Enabling),
                Err(PaneInputSubmitError::NotReady) => (),
                Err(error) => {
                    self.blocked.set(true);
                    self.submit_failed(error);
                }
            }
        }
        self.publish();
    }

    fn new(
        view: Weak<ForegroundPane>,
        generation: Rc<Cell<u64>>,
        foreground: bool,
        transport: PaneInputSender,
        receipts: mpsc::UnboundedSender<Receipt>,
    ) -> Self {
        let current = generation.get().wrapping_add(1);
        generation.set(current);
        Self {
            view,
            generation,
            current,
            foreground: Arc::new(AtomicBool::new(foreground)),
            running: Cell::new(false),
            blocked: Cell::new(false),
            retired: Cell::new(false),
            mode: Cell::new(Mode::Off),
            pending: Cell::new(0),
            submitting: Cell::new(false),
            notice: Cell::new(""),
            transport,
            receipts: RefCell::new(Some(receipts)),
        }
    }

    fn can_write(&self) -> bool {
        self.generation.get() == self.current
            && !self.retired.get()
            && !self.blocked.get()
            && self.running.get()
            && self.foreground.load(Ordering::Acquire)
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
        view.set_terminal_input_enabled(enabled);
        let status = match (self.notice.get(), self.mode.get(), self.retired.get()) {
            ("", Mode::Enabling, false) => "Enabling input…",
            ("", Mode::Disabling, false) => "Disabling input…",
            (notice, _, _) => notice,
        };
        view.set_terminal_input_status(status.into());
    }

    fn set_notice(&self, notice: &'static str) {
        if !matches!(self.notice.get(), UNKNOWN | ENTER_UNKNOWN) {
            self.notice.set(notice);
        }
    }

    fn completed(&self, kind: Kind, outcome: PaneInputOutcome) {
        use PaneInputOutcome::{
            Accepted, Canceled, Enabled, EnterUnknown, NoBytes, Rejected, TextOnly, Unknown,
        };
        if matches!(outcome, Unknown | EnterUnknown) {
            self.blocked.set(true);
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
                    Rejected => {
                        self.blocked.set(true);
                        self.set_notice("The pane did not grant input.");
                    }
                    Unknown => self.set_notice("Could not confirm the input grant."),
                    Canceled if self.mode.get() != Mode::Disabling && self.can_write() => {
                        self.blocked.set(true);
                        self.set_notice("The pane did not grant input.");
                    }
                    _ => (),
                }
            }
            Kind::Disable => {
                self.mode.set(Mode::Off);
                if matches!(outcome, Unknown | Rejected) {
                    self.blocked.set(true);
                    self.set_notice("Could not confirm that input was disabled.");
                }
            }
            Kind::Write | Kind::Submit => {
                if matches!(kind, Kind::Submit) {
                    self.submitting.set(false);
                }
                self.pending.set(self.pending.get() - 1);
                if outcome == Accepted {
                    if matches!(kind, Kind::Submit)
                        && self.notice.get() == "A terminal submission is still pending."
                    {
                        self.notice.set("");
                        self.publish();
                    }
                    return;
                }
                if matches!(
                    outcome,
                    Rejected | Unknown | EnterUnknown | TextOnly { grant_lost: true }
                ) {
                    self.blocked.set(true);
                    if self.mode.get() == Mode::On {
                        self.mode.set(Mode::Off);
                    }
                }
                match outcome {
                    Rejected => self.set_notice("Input was rejected. Unsent keys were discarded."),
                    Unknown => self.notice.set(UNKNOWN),
                    EnterUnknown => self.notice.set(ENTER_UNKNOWN),
                    TextOnly { .. } => self.set_notice("Text was queued; Enter was not sent."),
                    NoBytes => self.set_notice("This key produced no terminal input."),
                    Canceled if self.notice.get().is_empty() => {
                        self.set_notice("Unsent input was discarded.");
                    }
                    _ => (),
                }
            }
        }
        self.reconcile();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden() -> (State, PaneInputReceiver, mpsc::UnboundedReceiver<Receipt>) {
        let (transport, incoming) = pane_input_channel();
        let (receipts, replies) = mpsc::unbounded_channel();
        let state = State::new(
            Weak::default(),
            Rc::new(Cell::new(0)),
            false,
            transport,
            receipts,
        );
        (state, incoming, replies)
    }

    #[test]
    fn late_grant_cannot_restore_input_after_focus_revocation() {
        let (state, _incoming, _replies) = hidden();
        state.running.set(true);
        assert!(!state.can_enable());
        state.foreground.store(true, Ordering::Release);
        assert!(state.can_enable());
        state.mode.set(Mode::Enabling);

        state.foreground.store(false, Ordering::Release);
        state.mode.set(Mode::Disabling);
        state.completed(Kind::Enable, PaneInputOutcome::Enabled);
        assert_eq!(state.mode.get(), Mode::Disabling);
        assert!(!state.can_write());

        state.completed(Kind::Disable, PaneInputOutcome::Disabled);
        state.foreground.store(true, Ordering::Release);
        assert_eq!(state.mode.get(), Mode::Off);
        assert!(state.can_enable());
    }

    #[test]
    fn input_before_grant_is_reported_without_entering_the_queue() {
        let (state, _incoming, mut replies) = hidden();
        state.foreground.store(true, Ordering::Release);
        state.running.set(true);
        state.mode.set(Mode::Enabling);

        assert!(!state.write(PaneInput::Submit("early".into())));

        assert_eq!(state.pending.get(), 0);
        assert!(replies.try_recv().is_err());
        assert_eq!(
            state.notice.get(),
            "Input is not ready. This input was not sent."
        );
    }

    #[test]
    fn a_key_that_produced_no_bytes_does_not_remove_the_current_grant() {
        let (state, _incoming, _replies) = hidden();
        state.foreground.store(true, Ordering::Release);
        state.running.set(true);
        state.mode.set(Mode::On);
        state.pending.set(1);

        state.completed(Kind::Write, PaneInputOutcome::NoBytes);

        assert_eq!(state.pending.get(), 0);
        assert_eq!(state.mode.get(), Mode::On);
        assert!(state.can_write());
        assert_eq!(state.notice.get(), "This key produced no terminal input.");
    }

    #[test]
    fn accepted_text_with_unconfirmed_enter_retires_input_and_preserves_notice() {
        let (state, _incoming, _replies) = hidden();
        state.foreground.store(true, Ordering::Release);
        state.running.set(true);
        state.mode.set(Mode::On);
        state.pending.set(2);
        state.submitting.set(true);

        state.completed(Kind::Submit, PaneInputOutcome::EnterUnknown);
        state.completed(Kind::Write, PaneInputOutcome::Canceled);

        assert!(!state.submitting.get());
        assert!(!state.can_enable());
        assert_eq!(state.notice.get(), ENTER_UNKNOWN);
    }

    #[test]
    fn unknown_write_retires_input_even_after_old_receipts_are_drained() {
        let (state, _incoming, _replies) = hidden();
        state.foreground.store(true, Ordering::Release);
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
