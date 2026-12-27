use super::{MAX_ACK, NativeClient, control_payload, native_payload};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    KeyAction, KeyEvent, Operation, PaneRequest, RequestFailure, RequestOutcome, Response, Size,
    ViewSpec,
};
use std::{fmt, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const COMMAND_CAPACITY: usize = 16;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const INPUT_TIMEOUT: Duration = Duration::from_secs(10);

/// One deliberate input action for the currently observed pane.
pub enum PaneInput {
    /// Request application input for the exact projected, running pane. After a write was refused
    /// with [`PaneInputSubmitError::Full`], this is also what admits writes again.
    Enable,
    /// Immediately fence local input and revoke the native view's grant.
    Disable,
    /// Send exact committed UTF-8 bytes, without adding a newline.
    Text(String),
    /// Send a single-line draft, then a distinct Enter only after text queue acceptance.
    /// An empty draft sends Enter alone. Control characters in the draft are rejected.
    Submit(String),
    /// Send a semantic key press or repeat through native terminal encoding.
    Key {
        /// Physical key code in the native W3C spelling, not committed text.
        key: String,
        /// Native `KeyEvent` modifier mask.
        modifiers: u16,
        /// Whether this action repeats a held key.
        repeat: bool,
    },
}

/// Result of a submitted input action. No outcome causes automatic replay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneInputOutcome {
    /// The daemon confirmed the view's input grant, and it has not been canceled locally.
    Enabled,
    /// Input is disabled and any previously confirmed native grant was revoked.
    Disabled,
    /// The daemon acknowledged queueing the write once, not PTY consumption.
    Accepted,
    /// The native terminal encoder produced no bytes in the current terminal mode.
    NoBytes,
    /// The text was queued, but Enter was conclusively not queued.
    TextOnly {
        /// A failed native request revoked the old grant.
        grant_lost: bool,
    },
    /// Text was queued but the Enter request has no conclusive receipt.
    EnterUnknown,
    /// The command was not accepted and is not retried.
    Rejected,
    /// An exchange began but no conclusive receipt established its outcome.
    Unknown,
    /// The action was fenced before dispatch, or its grant was superseded before use.
    Canceled,
}

/// Why a command was not queued by the foreground sender.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneInputSubmitError {
    /// Backpressure: the bounded command queue or priority disable slot is full. Every later write
    /// is refused like this too, until [`PaneInput::Enable`]: sent without the refused one, it
    /// could complete something else than what was typed.
    Full,
    /// The exact pane attachment's input worker is gone.
    Closed,
    /// The pane is not running and projected, or the write has no unfenced grant.
    NotReady,
    /// The text is empty where prohibited, too long, or a draft contains control characters.
    InvalidText,
}

impl fmt::Display for PaneInputSubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "pane input queue is full",
            Self::Closed => "pane input attachment closed",
            Self::NotReady => "pane input is not enabled",
            Self::InvalidText => "invalid pane input text",
        })
    }
}

impl std::error::Error for PaneInputSubmitError {}

/// Submit actions to one exact pane watch, never to a replacement attachment.
pub struct PaneInputSender {
    commands: mpsc::Sender<Command>,
    disable: mpsc::Sender<Receipt>,
    gate: watch::Sender<Gate>,
    viewport: watch::Sender<Viewport>,
    running: watch::Receiver<bool>,
}

/// Input command consumer, owned by a single pane watch.
pub struct PaneInputReceiver {
    commands: mpsc::Receiver<Command>,
    disable: mpsc::Receiver<Receipt>,
    gate: watch::Sender<Gate>,
    viewport: watch::Receiver<Viewport>,
    pub(super) running: watch::Sender<bool>,
    pub(super) clipboard: Option<super::ClipboardReceiver>,
}

/// Create a bounded input queue and a separate priority slot for revocation.
pub fn pane_input_channel() -> (PaneInputSender, PaneInputReceiver) {
    let (commands, incoming) = mpsc::channel(COMMAND_CAPACITY);
    let (disable, revocations) = mpsc::channel(1);
    let (gate, _) = watch::channel(Gate::default());
    let (running, live) = watch::channel(false);
    let (viewport, geometry) = watch::channel(Viewport::default());
    (
        PaneInputSender {
            commands,
            disable,
            gate: gate.clone(),
            running: live,
            viewport,
        },
        PaneInputReceiver {
            commands: incoming,
            disable: revocations,
            gate,
            running,
            viewport: geometry,
            clipboard: None,
        },
    )
}

impl PaneInputSender {
    /// Publish focused terminal geometry, or release sizing eligibility with `None`.
    /// Geometry changes coalesce; only a new focus claims sizing activity.
    /// Invalid dimensions are rejected without changing the existing policy.
    pub fn set_viewport(&self, size: Option<Size>) -> Result<()> {
        if let Some(size) = size {
            bkpr_protocol::valid_size(size)?;
        }
        self.viewport.send_if_modified(|viewport| {
            if viewport.size == size {
                return false;
            }
            if viewport.size.is_none() && size.is_some() {
                viewport.activation = viewport.activation.wrapping_add(1);
            }
            viewport.size = size;
            true
        });
        Ok(())
    }

    /// Reclaim sizing after deliberate interaction with this already-focused pane.
    /// A view without focused geometry remains ineligible.
    pub fn activate_viewport(&self) {
        self.viewport.send_if_modified(|viewport| {
            if viewport.size.is_none() {
                return false;
            }
            viewport.activation = viewport.activation.wrapping_add(1);
            true
        });
    }

    /// Subscribe to acknowledged projection and running lifecycle for this attachment.
    /// The value starts false, is revoked on non-running metadata, and closes on teardown.
    pub fn running(&self) -> watch::Receiver<bool> {
        self.running.clone()
    }

    /// Submit without waiting. Disable fences old actions even if revocation is already queued.
    /// Keep the receipt if the distinction between canceled and ambiguous matters to the caller.
    pub fn try_send(
        &self,
        command: PaneInput,
    ) -> std::result::Result<oneshot::Receiver<PaneInputOutcome>, PaneInputSubmitError> {
        use PaneInputSubmitError as Error;
        let kind = match command {
            PaneInput::Disable => {
                // Hold the gate across admission so a concurrent Enable cannot
                // be dequeued before the revocation that invalidated its predecessor.
                let mut result = Err(Error::Full);
                self.gate.send_modify(|gate| {
                    gate.revoke();
                    result = self
                        .disable
                        .try_reserve()
                        .map_err(submit_error)
                        .map(|permit| {
                            let (reply, receipt) = Receipt::new();
                            permit.send(reply);
                            receipt
                        });
                });
                return result;
            }
            PaneInput::Enable => Input::Enable,
            PaneInput::Text(text) => {
                if text.is_empty() || text.len() > MAX_TEXT_BYTES {
                    return Err(Error::InvalidText);
                }
                Input::Text(text)
            }
            PaneInput::Submit(text) => {
                if text.len() > MAX_TEXT_BYTES || text.chars().any(char::is_control) {
                    return Err(Error::InvalidText);
                }
                Input::Submit(text)
            }
            PaneInput::Key {
                key,
                modifiers,
                repeat,
            } => Input::Key(native_key(key, modifiers, repeat)),
        };
        if self.commands.is_closed() {
            return Err(Error::Closed);
        }
        // Hold the gate across admission, so that no write slips in after a refused one.
        let mut result = Err(Error::NotReady);
        self.gate.send_if_modified(|gate| {
            result = self.admit(gate, kind);
            // Nothing that waits for the gate depends on `refused`.
            false
        });
        result
    }

    fn admit(
        &self,
        gate: &mut Gate,
        kind: Input,
    ) -> std::result::Result<oneshot::Receiver<PaneInputOutcome>, PaneInputSubmitError> {
        let enable = matches!(kind, Input::Enable);
        if !*self.running.borrow() || (!enable && !gate.ready) {
            return Err(PaneInputSubmitError::NotReady);
        }
        if !enable && gate.refused {
            return Err(PaneInputSubmitError::Full);
        }
        let permit = self.commands.try_reserve().map_err(|error| {
            let error = submit_error(error);
            gate.refused |= error == PaneInputSubmitError::Full;
            error
        })?;
        gate.refused = false;
        let (receipt, result) = Receipt::new();
        permit.send(Command {
            epoch: gate.epoch,
            kind,
            receipt,
        });
        Ok(result)
    }
}

impl Drop for PaneInputSender {
    fn drop(&mut self) {
        self.gate.send_modify(Gate::revoke);
    }
}

fn submit_error(error: mpsc::error::TrySendError<()>) -> PaneInputSubmitError {
    match error {
        mpsc::error::TrySendError::Full(()) => PaneInputSubmitError::Full,
        mpsc::error::TrySendError::Closed(()) => PaneInputSubmitError::Closed,
    }
}

#[derive(Default)]
struct Gate {
    epoch: u64,
    ready: bool,
    /// A write found the queue full, and input was not enabled again since.
    refused: bool,
}

impl Gate {
    fn revoke(&mut self) {
        self.ready = false;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn allows(&self, epoch: u64) -> bool {
        self.ready && self.epoch == epoch
    }
}

struct Receipt {
    reply: Option<oneshot::Sender<PaneInputOutcome>>,
    dispatched: bool,
    text_accepted: bool,
}

impl Receipt {
    fn new() -> (Self, oneshot::Receiver<PaneInputOutcome>) {
        let (reply, result) = oneshot::channel();
        (
            Self {
                reply: Some(reply),
                dispatched: false,
                text_accepted: false,
            },
            result,
        )
    }

    fn finish(mut self, result: PaneInputOutcome) {
        let _ = self
            .reply
            .take()
            .expect("unused input receipt")
            .send(result);
    }

    fn failed(&self) -> PaneInputOutcome {
        if self.dispatched {
            PaneInputOutcome::Unknown
        } else {
            PaneInputOutcome::Rejected
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(if self.dispatched {
                if self.text_accepted {
                    PaneInputOutcome::EnterUnknown
                } else {
                    PaneInputOutcome::Unknown
                }
            } else if self.text_accepted {
                PaneInputOutcome::TextOnly { grant_lost: false }
            } else {
                PaneInputOutcome::Canceled
            });
        }
    }
}

struct Command {
    epoch: u64,
    kind: Input,
    receipt: Receipt,
}

enum Input {
    Enable,
    Text(String),
    Submit(String),
    Key(KeyEvent),
}

fn enter(view_id: &str) -> PaneRequest {
    PaneRequest::Key {
        view_id: view_id.to_owned(),
        event: native_key("Enter".into(), 0, false),
    }
}

fn native_key(key: String, modifiers: u16, repeat: bool) -> KeyEvent {
    let unshifted = match key.as_bytes() {
        [b'K', b'e', b'y', letter @ b'A'..=b'Z'] => letter.to_ascii_lowercase(),
        [b'D', b'i', b'g', b'i', b't', digit @ b'0'..=b'9'] => *digit,
        b"Space" => b' ',
        b"Backquote" => b'`',
        b"Backslash" => b'\\',
        b"BracketLeft" => b'[',
        b"BracketRight" => b']',
        b"Comma" => b',',
        b"Equal" => b'=',
        b"Minus" => b'-',
        b"Period" => b'.',
        b"Quote" => b'\'',
        b"Semicolon" => b';',
        b"Slash" => b'/',
        _ => 0,
    };
    KeyEvent {
        key,
        modifiers,
        text: String::new(),
        action: if repeat {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        },
        unshifted_codepoint: u32::from(unshifted),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Viewport {
    size: Option<Size>,
    activation: u64,
}

fn viewport_spec(input: bool, clipboard: bool, viewport: Viewport) -> ViewSpec {
    let mut spec = pane_view_spec(input, clipboard);
    if let Some(size) = viewport.size {
        spec.size = size;
        spec.interactive = true;
    }
    spec
}

pub(super) fn pane_view_spec(input: bool, clipboard: bool) -> ViewSpec {
    ViewSpec {
        // This valid placeholder can never lease the PTY geometry.
        size: Size {
            rows: 24,
            cols: 80,
            cell_width: 8,
            cell_height: 16,
        },
        visible: true,
        interactive: false,
        input,
        clipboard,
        kitty_graphics: false,
    }
}

struct WriteGate {
    updates: watch::Receiver<Gate>,
    running: watch::Receiver<bool>,
}

impl WriteGate {
    async fn send(
        &mut self,
        client: &mut NativeClient<'_>,
        operation: &Operation,
        current: &watch::Sender<Gate>,
        receipt: &mut Receipt,
        epoch: u64,
    ) -> PaneInputOutcome {
        let Self { updates, running } = self;
        let response = tokio::select! {
            biased;
            _ = updates.wait_for(|gate| !gate.allows(epoch)) => None,
            _ = running.wait_for(|running| !*running) => None,
            response = timeout(INPUT_TIMEOUT, client.request_response(operation, MAX_ACK, || {
                let gate = current.borrow();
                // Lifecycle updates and dispatch run on the same worker. The
                // biased running branch above still guards stream-open waits.
                ensure!(gate.allows(epoch), "pane input fenced before dispatch");
                receipt.dispatched = true;
                Ok(())
            })) => Some(response),
        };
        match response {
            Some(Ok(Ok(response))) => input_outcome(response),
            _ if receipt.dispatched => PaneInputOutcome::Unknown,
            _ if !current.borrow().allows(epoch) || !*running.borrow() => {
                PaneInputOutcome::Canceled
            }
            _ => PaneInputOutcome::Rejected,
        }
    }
}

impl PaneInputReceiver {
    fn view_spec(&self, input: bool, clipboard: bool) -> ViewSpec {
        viewport_spec(input, clipboard, *self.viewport.borrow())
    }

    /// Add clipboard consent for this view without granting keyboard input or sizing.
    /// The caller must handle and explicitly answer the returned channel's pending requests.
    pub fn with_clipboard(mut self, clipboard: super::ClipboardReceiver) -> Self {
        self.clipboard = Some(clipboard);
        self
    }

    pub(super) async fn run(
        mut self,
        client: NativeClient<'_>,
        pane_id: &str,
        view_id: &str,
    ) -> Result<()> {
        let Some(clipboard) = self.clipboard.take() else {
            return self.run_input(client, pane_id, view_id, false).await;
        };
        let clipboard_client = client.fork();
        tokio::select! {
            result = self.run_input(client, pane_id, view_id, true) => {
                result?;
                bail!("pane control attachment closed");
            },
            result = clipboard.run(clipboard_client, pane_id, view_id) => result,
        }
    }

    async fn run_input(
        mut self,
        mut client: NativeClient<'_>,
        pane_id: &str,
        view_id: &str,
        clipboard: bool,
    ) -> Result<()> {
        let mut running = self.running.subscribe();
        if running.wait_for(|running| *running).await.is_err() {
            return Ok(());
        }
        let mut armed = false;
        let mut activated = 0;
        let mut gate = WriteGate {
            updates: self.gate.subscribe(),
            running: running.clone(),
        };
        let mut operation = Operation::Pane {
            pane_id: pane_id.to_owned(),
            request: PaneRequest::Inspect,
        };
        let set_request = |operation: &mut Operation, next| {
            let Operation::Pane { request, .. } = operation else {
                unreachable!();
            };
            *request = next;
        };
        loop {
            let Command {
                epoch,
                kind,
                mut receipt,
            } = tokio::select! {
                biased;
                _ = running.wait_for(|running| !*running) => break,
                changed = self.viewport.changed() => {
                    if changed.is_err() { break; }
                    let viewport = *self.viewport.borrow_and_update();
                    let activate = viewport.size.is_some() && viewport.activation != activated;
                    let mut dispatched = false;
                    let result = change_policy(
                        &mut client, pane_id, view_id,
                        viewport_spec(armed, clipboard, viewport), activate,
                        || {
                            ensure!(*self.viewport.borrow() == viewport, "viewport superseded before dispatch");
                            dispatched = true;
                            Ok(())
                        },
                    ).await;
                    if result.is_err() && !dispatched && *self.viewport.borrow() != viewport {
                        continue;
                    }
                    result?;
                    if activate { activated = viewport.activation; }
                    continue;
                }
                disable = self.disable.recv() => {
                    let Some(receipt) = disable else { break };
                    revoke(&mut client, pane_id, view_id, self.view_spec(false, clipboard), &mut armed, Some(receipt)).await?;
                    continue;
                }
                command = self.commands.recv() => match command {
                    Some(command) => command,
                    None => break,
                }
            };
            if self.gate.borrow().epoch != epoch {
                continue;
            }
            // A revocation admitted between the select's two receive polls
            // must still precede any newly fenced command from the queue.
            if let Ok(disable) = self.disable.try_recv() {
                revoke(
                    &mut client,
                    pane_id,
                    view_id,
                    self.view_spec(false, clipboard),
                    &mut armed,
                    Some(disable),
                )
                .await?;
                if self.gate.borrow().epoch != epoch {
                    continue;
                }
            }
            let current = || self.gate.borrow().epoch == epoch && *running.borrow();
            let (request, then_enter) = match kind {
                Input::Enable => {
                    if !armed {
                        // Finish the policy exchange before any subsequent revocation.
                        // A missing receipt retires the entire attachment rather than
                        // risk a late Enable after an independently processed Disable.
                        if let Err(error) = change_policy(
                            &mut client,
                            pane_id,
                            view_id,
                            self.view_spec(true, clipboard),
                            false,
                            || {
                                ensure!(current(), "pane input grant fenced before dispatch");
                                receipt.dispatched = true;
                                Ok(())
                            },
                        )
                        .await
                        {
                            if !receipt.dispatched && !current() {
                                continue;
                            }
                            let outcome = receipt.failed();
                            receipt.finish(outcome);
                            return Err(error);
                        }
                        armed = true;
                    }
                    let ready = self.gate.send_if_modified(|gate| {
                        if gate.epoch != epoch || !*running.borrow() {
                            return false;
                        }
                        gate.ready = true;
                        true
                    });
                    receipt.finish(if ready {
                        PaneInputOutcome::Enabled
                    } else {
                        PaneInputOutcome::Canceled
                    });
                    continue;
                }
                Input::Text(text) => (
                    PaneRequest::Input {
                        view_id: view_id.to_owned(),
                        data: text.into_bytes(),
                    },
                    false,
                ),
                Input::Submit(text) if !text.is_empty() => (
                    PaneRequest::Input {
                        view_id: view_id.to_owned(),
                        data: text.into_bytes(),
                    },
                    true,
                ),
                Input::Submit(_) => (enter(view_id), false),
                Input::Key(event) => (
                    PaneRequest::Key {
                        view_id: view_id.to_owned(),
                        event,
                    },
                    false,
                ),
            };
            set_request(&mut operation, request);
            let mut outcome = gate
                .send(&mut client, &operation, &self.gate, &mut receipt, epoch)
                .await;
            if then_enter && outcome == PaneInputOutcome::Accepted {
                receipt.dispatched = false;
                receipt.text_accepted = true;
                set_request(&mut operation, enter(view_id));
                outcome = gate
                    .send(&mut client, &operation, &self.gate, &mut receipt, epoch)
                    .await;
            }
            let result = if receipt.text_accepted {
                match outcome {
                    PaneInputOutcome::Accepted => outcome,
                    PaneInputOutcome::Unknown => PaneInputOutcome::EnterUnknown,
                    _ => PaneInputOutcome::TextOnly {
                        grant_lost: outcome == PaneInputOutcome::Rejected,
                    },
                }
            } else {
                outcome
            };
            if matches!(
                outcome,
                PaneInputOutcome::Rejected | PaneInputOutcome::Unknown
            ) {
                self.gate.send_if_modified(|gate| {
                    if gate.epoch != epoch {
                        return false;
                    }
                    gate.revoke();
                    true
                });
                receipt.finish(result);
                if outcome == PaneInputOutcome::Unknown {
                    // Even a confirmed Disable wouldn't make re-enabling this
                    // view safe: the old command could still reach native admission.
                    bail!("native pane input outcome unknown; retiring attachment");
                }
                revoke(
                    &mut client,
                    pane_id,
                    view_id,
                    self.view_spec(false, clipboard),
                    &mut armed,
                    None,
                )
                .await?;
            } else {
                receipt.finish(result);
            }
        }
        revoke(
            &mut client,
            pane_id,
            view_id,
            viewport_spec(false, clipboard, Viewport::default()),
            &mut armed,
            None,
        )
        .await
    }
}

impl Drop for PaneInputReceiver {
    fn drop(&mut self) {
        self.gate.send_modify(Gate::revoke);
        self.running
            .send_if_modified(|running| std::mem::replace(running, false));
    }
}

async fn revoke(
    client: &mut NativeClient<'_>,
    pane_id: &str,
    view_id: &str,
    spec: ViewSpec,
    armed: &mut bool,
    mut receipt: Option<Receipt>,
) -> Result<()> {
    let result = if *armed {
        change_policy(client, pane_id, view_id, spec, false, || {
            if let Some(receipt) = receipt.as_mut() {
                receipt.dispatched = true;
            }
            Ok(())
        })
        .await
    } else {
        Ok(())
    };
    if let Some(receipt) = receipt {
        let outcome = if result.is_ok() {
            PaneInputOutcome::Disabled
        } else {
            receipt.failed()
        };
        receipt.finish(outcome);
    }
    *armed = false;
    result
}

async fn change_policy(
    client: &mut NativeClient<'_>,
    pane_id: &str,
    view_id: &str,
    spec: ViewSpec,
    activate: bool,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let operation = Operation::Pane {
        pane_id: pane_id.to_owned(),
        request: if activate {
            PaneRequest::Activate {
                view_id: view_id.to_owned(),
                spec,
            }
        } else {
            PaneRequest::Update {
                view_id: view_id.to_owned(),
                spec,
            }
        },
    };
    let response = timeout(
        INPUT_TIMEOUT,
        client.request_response(&operation, MAX_ACK, before_write),
    )
    .await
    .context("native pane input policy deadline expired")??;
    ensure!(
        control_payload(native_payload(response)?)?["updated"].as_bool() == Some(true),
        "unconfirmed native pane input policy"
    );
    Ok(())
}

fn input_outcome(response: Response) -> PaneInputOutcome {
    if !response.ok && response.result.is_none() {
        return match response.failure {
            Some(
                RequestFailure::Busy { .. }
                | RequestFailure::SessionClosing {
                    outcome: RequestOutcome::NotDispatched,
                },
            ) => PaneInputOutcome::Rejected,
            _ => PaneInputOutcome::Unknown,
        };
    }
    let Ok(receipt) = native_payload(response).and_then(control_payload) else {
        return PaneInputOutcome::Unknown;
    };
    match (
        receipt["accepted"].as_bool(),
        receipt["semantics"].as_str(),
        receipt.get("write_id"),
    ) {
        (Some(true), Some("queued_once_no_replay"), Some(id))
            if id.as_u64().is_some_and(|id| id > 0) =>
        {
            PaneInputOutcome::Accepted
        }
        (Some(true), Some("queued_once_no_replay"), Some(serde_json::Value::Null)) => {
            PaneInputOutcome::NoBytes
        }
        (Some(false), Some("execution_completed"), Some(serde_json::Value::Null)) => {
            PaneInputOutcome::Rejected
        }
        _ => PaneInputOutcome::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive_mux;
    use bkpr_protocol::{ClientAuthority, PROTOCOL_VERSION, Payload, wire};
    use serde_json::json;
    use std::{future::poll_fn, pin::pin};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::compat::{FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

    fn key(key: &str, modifiers: u16, repeat: bool) -> PaneInput {
        PaneInput::Key {
            key: key.to_owned(),
            modifiers,
            repeat,
        }
    }

    #[test]
    fn disable_fences_saturated_queue_and_teardown_resolves_receipts() {
        let (sender, mut receiver) = pane_input_channel();
        let running = sender.running();
        assert!(!*running.borrow());
        assert_eq!(
            sender.try_send(PaneInput::Enable).unwrap_err(),
            PaneInputSubmitError::NotReady
        );
        assert_eq!(
            sender.try_send(key("Enter", 0, false)).unwrap_err(),
            PaneInputSubmitError::NotReady
        );
        receiver.running.send_replace(true);
        for invalid in [
            "part\ncommand".to_owned(),
            "part\rcommand".to_owned(),
            "x".repeat(MAX_TEXT_BYTES + 1),
        ] {
            assert_eq!(
                sender.try_send(PaneInput::Submit(invalid)).unwrap_err(),
                PaneInputSubmitError::InvalidText
            );
        }
        assert!(receiver.commands.try_recv().is_err());
        receiver.gate.send_modify(|gate| gate.ready = true);
        let mut pending = Vec::new();
        for _ in 0..COMMAND_CAPACITY {
            pending.push(sender.try_send(key("Enter", 0, false)).unwrap());
        }
        assert_eq!(
            sender.try_send(key("Enter", 0, false)).unwrap_err(),
            PaneInputSubmitError::Full
        );
        let mut disabled = sender.try_send(PaneInput::Disable).unwrap();
        assert_eq!(
            sender.try_send(PaneInput::Disable).unwrap_err(),
            PaneInputSubmitError::Full
        );
        assert_eq!(
            sender.try_send(key("Enter", 0, false)).unwrap_err(),
            PaneInputSubmitError::NotReady
        );
        let queued = receiver.commands.try_recv().unwrap();
        assert!(!receiver.gate.borrow().allows(queued.epoch));
        drop(queued);
        drop(receiver);
        assert!(running.has_changed().is_err());
        assert!(!*running.borrow());
        assert_eq!(disabled.try_recv().unwrap(), PaneInputOutcome::Canceled);
        for mut receipt in pending {
            assert_eq!(receipt.try_recv().unwrap(), PaneInputOutcome::Canceled);
        }
    }

    #[test]
    fn a_refused_key_holds_back_later_input_until_it_is_enabled_again() {
        let stalled = || {
            let (sender, receiver) = pane_input_channel();
            receiver.running.send_replace(true);
            receiver.gate.send_modify(|gate| gate.ready = true);
            (sender, receiver)
        };
        let (sender, mut receiver) = stalled();
        let mut accepted: Vec<_> = (0..COMMAND_CAPACITY)
            .map(|_| sender.try_send(PaneInput::Text("a".into())).unwrap())
            .collect();
        let refused = |input| sender.try_send(input).unwrap_err() == PaneInputSubmitError::Full;
        assert!(refused(PaneInput::Text(")".into())));
        assert!(refused(PaneInput::Enable), "no room to resume yet");

        // The pane catches up. What was accepted is still sent, and nothing after the refused key.
        for receipt in &mut accepted {
            let queued = receiver.commands.try_recv().unwrap();
            assert!(receiver.gate.borrow().allows(queued.epoch));
            assert!(matches!(&queued.kind, Input::Text(text) if text == "a"));
            queued.receipt.finish(PaneInputOutcome::Accepted);
            assert_eq!(receipt.try_recv().unwrap(), PaneInputOutcome::Accepted);
        }
        assert!(refused(key("Enter", 0, false)));
        assert!(refused(key("Enter", 0, true)));
        assert!(refused(PaneInput::Submit("ls".into())));
        assert!(receiver.commands.try_recv().is_err());

        // Another pane is not concerned.
        let (other, mut others) = stalled();
        let _receipt = other.try_send(key("Enter", 0, false)).unwrap();
        assert!(others.commands.try_recv().is_ok());

        let _enabled = sender.try_send(PaneInput::Enable).unwrap();
        let _receipt = sender.try_send(key("KeyC", 2, false)).unwrap();
        let next = receiver.commands.try_recv().unwrap();
        assert!(matches!(next.kind, Input::Enable));
        let next = receiver.commands.try_recv().unwrap();
        assert!(matches!(&next.kind, Input::Key(event) if event.key == "KeyC"));
        assert!(
            receiver.commands.try_recv().is_err(),
            "something was replayed"
        );
    }

    #[tokio::test]
    async fn exact_pane_native_keys_and_text_require_the_current_grant() {
        let (sender, receiver) = pane_input_channel();
        let running = sender.running();
        receiver.running.send_replace(true);
        let (client_io, server_io) = tokio::io::duplex(MAX_ACK);
        let (opens, requests) = mpsc::channel(1);
        let client_mux =
            yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
        let mut server_mux =
            yamux::Connection::new(server_io.compat(), Default::default(), yamux::Mode::Server);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };

        let server = async {
            for expected in [
                Expected::Policy(true),
                Expected::Key("KeyC", 2, KeyAction::Press, u32::from('c')),
                Expected::Key("ArrowUp", 0, KeyAction::Repeat, 0),
                Expected::Text("hé"),
                Expected::Text("draft"),
                Expected::Key("Enter", 0, KeyAction::Press, 0),
                Expected::Key("Enter", 0, KeyAction::Press, 0),
                Expected::RejectedText("withheld"),
                Expected::Policy(false),
                Expected::Policy(true),
                Expected::Policy(false),
                Expected::Policy(true),
                Expected::Key("Backspace", 0, KeyAction::Press, 0),
                Expected::Policy(false),
            ] {
                let stream = poll_fn(|cx| server_mux.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let mut reply = pin!(confirm_request(stream, expected));
                tokio::select! {
                    biased;
                    () = &mut reply => {}
                    _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)) => panic!("unexpected native stream"),
                }
            }
            let _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)).await;
        };
        let exercise = async move {
            let enable = sender.try_send(PaneInput::Enable).unwrap();
            assert_eq!(enable.await.unwrap(), PaneInputOutcome::Enabled);
            let ctrl_c = sender.try_send(key("KeyC", 2, false)).unwrap();
            let repeated_up = sender.try_send(key("ArrowUp", 0, true)).unwrap();
            let text = sender.try_send(PaneInput::Text("hé".into())).unwrap();
            for reply in [ctrl_c, repeated_up, text] {
                assert_eq!(reply.await.unwrap(), PaneInputOutcome::Accepted);
            }
            for draft in ["draft", ""] {
                let receipt = sender.try_send(PaneInput::Submit(draft.into())).unwrap();
                assert_eq!(receipt.await.unwrap(), PaneInputOutcome::Accepted);
            }
            let rejected = sender
                .try_send(PaneInput::Submit("withheld".into()))
                .unwrap();
            assert_eq!(rejected.await.unwrap(), PaneInputOutcome::Rejected);
            assert_eq!(
                sender.try_send(key("Enter", 0, false)).unwrap_err(),
                PaneInputSubmitError::NotReady
            );
            let enable = sender.try_send(PaneInput::Enable).unwrap();
            assert_eq!(enable.await.unwrap(), PaneInputOutcome::Enabled);
            let disable = sender.try_send(PaneInput::Disable).unwrap();
            assert_eq!(disable.await.unwrap(), PaneInputOutcome::Disabled);
            assert!(*running.borrow());
            assert!(running.has_changed().is_ok());
            assert_eq!(
                sender.try_send(key("Backspace", 0, false)).unwrap_err(),
                PaneInputSubmitError::NotReady
            );
            let enable = sender.try_send(PaneInput::Enable).unwrap();
            assert_eq!(enable.await.unwrap(), PaneInputOutcome::Enabled);
            let backspace = sender.try_send(key("Backspace", 0, false)).unwrap();
            assert_eq!(backspace.await.unwrap(), PaneInputOutcome::Accepted);
            let disable = sender.try_send(PaneInput::Disable).unwrap();
            assert_eq!(disable.await.unwrap(), PaneInputOutcome::Disabled);
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = async {
                    let (result, ()) = tokio::join!(receiver.run(client, "pane", "view"), exercise);
                    result.unwrap();
                } => {}
                result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                () = server => panic!("server transport ended"),
            }
        })
        .await
        .expect("pane input policy exchange stalled");
    }

    #[tokio::test]
    async fn focus_claims_size_but_geometry_and_input_changes_do_not_reclaim_it() {
        let portrait = Size {
            cols: 43,
            rows: 35,
            cell_width: 27,
            cell_height: 60,
        };
        let landscape = Size {
            cols: 80,
            rows: 18,
            ..portrait
        };
        let (sender, receiver) = pane_input_channel();
        receiver.running.send_replace(true);
        let (client_io, server_io) = tokio::io::duplex(MAX_ACK);
        let (opens, requests) = mpsc::channel(1);
        let client_mux =
            yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
        let mut server_mux =
            yamux::Connection::new(server_io.compat(), Default::default(), yamux::Mode::Server);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };
        let (sent, mut acknowledged) = mpsc::channel(1);
        let server = async {
            for expected in [
                Expected::Viewport(Some(portrait), true, false),
                Expected::Viewport(Some(portrait), false, true),
                Expected::Viewport(Some(landscape), false, true),
                Expected::Viewport(None, false, true),
                Expected::Viewport(Some(landscape), true, true),
                Expected::Viewport(Some(landscape), false, false),
                Expected::Viewport(None, false, false),
            ] {
                let stream = poll_fn(|cx| server_mux.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let mut reply = pin!(confirm_request(stream, expected));
                tokio::select! {
                    biased;
                    () = &mut reply => {}
                    _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)) => panic!("unexpected native stream"),
                }
                sent.send(()).await.unwrap();
            }
            let _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)).await;
        };
        let exercise = async move {
            sender.set_viewport(Some(portrait)).unwrap();
            acknowledged.recv().await.unwrap();
            assert_eq!(
                sender.try_send(PaneInput::Enable).unwrap().await.unwrap(),
                PaneInputOutcome::Enabled
            );
            acknowledged.recv().await.unwrap();
            for size in [Some(landscape), None, Some(landscape)] {
                sender.set_viewport(size).unwrap();
                acknowledged.recv().await.unwrap();
            }
            assert_eq!(
                sender.try_send(PaneInput::Disable).unwrap().await.unwrap(),
                PaneInputOutcome::Disabled
            );
            acknowledged.recv().await.unwrap();
            sender.set_viewport(None).unwrap();
            acknowledged.recv().await.unwrap();
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = async {
                    let (result, ()) = tokio::join!(receiver.run(client, "pane", "view"), exercise);
                    result.unwrap();
                } => {}
                result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                () = server => panic!("server transport ended"),
            }
        }).await.expect("viewport policy stalled");
    }

    #[tokio::test]
    async fn revoked_grant_cannot_dispatch_after_waiting_for_a_stream() {
        let (sender, receiver) = pane_input_channel();
        receiver.running.send_replace(true);
        let (opens, mut outgoing) = mpsc::channel(1);
        let (client_io, _server_io) = tokio::io::duplex(MAX_ACK);
        let mut mux =
            yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };
        let exercise = async move {
            let enable = sender.try_send(PaneInput::Enable).unwrap();
            let open = outgoing.recv().await.unwrap();
            let disable = sender.try_send(PaneInput::Disable).unwrap();
            let stream = poll_fn(|cx| mux.poll_new_outbound(cx)).await.unwrap();
            assert!(open.send(stream).is_ok());
            assert_eq!(enable.await.unwrap(), PaneInputOutcome::Canceled);
            assert_eq!(disable.await.unwrap(), PaneInputOutcome::Disabled);
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(receiver.run(client, "pane", "view"), exercise)
        })
        .await
        .expect("stale grant reached the native policy exchange");
        result.unwrap();
    }

    #[tokio::test]
    async fn revoked_composer_never_sends_enter_after_text_acceptance() {
        let (sender, receiver) = pane_input_channel();
        receiver.running.send_replace(true);
        let (client_io, server_io) = tokio::io::duplex(MAX_ACK);
        let (opens, mut outgoing) = mpsc::channel(1);
        let (relayed, requests) = mpsc::channel(1);
        let client_mux =
            yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
        let mut server_mux =
            yamux::Connection::new(server_io.compat(), Default::default(), yamux::Mode::Server);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let client = NativeClient {
            opens: &opens,
            codec: wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };

        let (enter_opened, enter_open) = oneshot::channel();
        let relay = async {
            for _ in 0..2 {
                relayed.send(outgoing.recv().await.unwrap()).await.unwrap();
            }
            let blocked_enter = outgoing.recv().await.unwrap();
            enter_opened.send(()).unwrap();
            // This open hasn't provided a stream. The next relayed stream
            // must be the policy revocation, never the fenced Enter.
            relayed.send(outgoing.recv().await.unwrap()).await.unwrap();
            drop(blocked_enter);
            std::future::pending::<()>().await;
        };
        let server = async {
            for expected in [
                Expected::Policy(true),
                Expected::Text("draft"),
                Expected::Policy(false),
            ] {
                let stream = poll_fn(|cx| server_mux.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let mut reply = pin!(confirm_request(stream, expected));
                tokio::select! {
                    biased;
                    () = &mut reply => {}
                    _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)) => panic!("unexpected native stream"),
                }
            }
            let _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)).await;
        };
        let exercise = async move {
            let enable = sender.try_send(PaneInput::Enable).unwrap();
            assert_eq!(enable.await.unwrap(), PaneInputOutcome::Enabled);
            let submitted = sender.try_send(PaneInput::Submit("draft".into())).unwrap();
            enter_open.await.unwrap();
            let disable = sender.try_send(PaneInput::Disable).unwrap();
            assert_eq!(
                submitted.await.unwrap(),
                PaneInputOutcome::TextOnly { grant_lost: false }
            );
            assert_eq!(disable.await.unwrap(), PaneInputOutcome::Disabled);
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = async {
                    let (result, ()) = tokio::join!(receiver.run(client, "pane", "view"), exercise);
                    result.unwrap();
                } => {}
                result = drive_mux(client_mux, requests) => panic!("client transport ended: {result:?}"),
                () = server => panic!("server transport ended"),
                () = relay => unreachable!(),
            }
        })
        .await
        .expect("focus loss did not fence the composer Enter stage");
    }

    #[derive(Clone, Copy)]
    enum Expected {
        Policy(bool),
        Viewport(Option<Size>, bool, bool),
        Key(&'static str, u16, KeyAction, u32),
        Text(&'static str),
        RejectedText(&'static str),
    }

    async fn confirm_request(stream: yamux::Stream, expected: Expected) {
        let mut stream = stream.compat();
        let mut header = [0; wire::HEADER_LEN];
        stream.read_exact(&mut header).await.unwrap();
        let length = wire::frame_payload_len(&header, wire::Kind::Request, MAX_ACK).unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let request = wire::decode_request(&body).unwrap();
        let Operation::Client { authority, request } = request.operation else {
            panic!("expected authenticated view operation");
        };
        assert_eq!(authority.client_id, "observer");
        assert_eq!(authority.token, "fixture");
        let Operation::Pane { pane_id, request } = *request else {
            panic!("expected exact pane request");
        };
        assert_eq!(pane_id, "pane");
        let queued =
            || json!({"accepted": true, "write_id": 1, "semantics": "queued_once_no_replay"});
        let receipt = match (expected, request) {
            (Expected::Viewport(size, activate, input), request) => {
                assert_eq!(matches!(request, PaneRequest::Activate { .. }), activate);
                let (view_id, spec) = match request {
                    PaneRequest::Update { view_id, spec }
                    | PaneRequest::Activate { view_id, spec } => (view_id, spec),
                    other => panic!("expected view policy, got {other:?}"),
                };
                assert_eq!(view_id, "view");
                assert_eq!(spec.interactive, size.is_some());
                if let Some(size) = size {
                    assert_eq!(spec.size, size);
                }
                assert_eq!(spec.input, input);
                assert!(!spec.clipboard);
                json!({"updated": true})
            }
            (Expected::Policy(enabled), PaneRequest::Update { view_id, spec }) => {
                assert_eq!(view_id, "view");
                assert!(spec.visible);
                assert!(!spec.clipboard && !spec.interactive);
                assert_eq!(spec.input, enabled);
                json!({"updated": true})
            }
            (
                Expected::Key(key, modifiers, action, unshifted),
                PaneRequest::Key { view_id, event },
            ) => {
                assert_eq!(view_id, "view");
                assert_eq!(event.key, key);
                assert_eq!(event.modifiers, modifiers);
                assert_eq!(event.action, action);
                assert_eq!(event.unshifted_codepoint, unshifted);
                assert!(event.text.is_empty());
                queued()
            }
            (
                Expected::Text(text) | Expected::RejectedText(text),
                PaneRequest::Input { view_id, data },
            ) => {
                assert_eq!(view_id, "view");
                assert_eq!(data, text.as_bytes());
                if matches!(expected, Expected::RejectedText(_)) {
                    json!({"accepted": false, "write_id": null, "semantics": "execution_completed"})
                } else {
                    queued()
                }
            }
            (_, request) => panic!("unexpected pane request: {request:?}"),
        };
        let mut codec = wire::Codec::new();
        let mut frame = Vec::new();
        let reply = codec
            .encode_response(&Response {
                version: PROTOCOL_VERSION,
                ok: true,
                result: Some(Payload::Control(receipt)),
                error: None,
                failure: None,
            })
            .unwrap();
        wire::write_frame(&mut frame, wire::Kind::Response, reply).unwrap();
        stream.write_all(&frame).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[test]
    fn dropped_exchange_distinguishes_prewrite_from_possible_dispatch() {
        let (before, mut before_result) = Receipt::new();
        let (mut after, mut after_result) = Receipt::new();
        after.dispatched = true;
        drop(before);
        drop(after);
        assert_eq!(
            before_result.try_recv().unwrap(),
            PaneInputOutcome::Canceled
        );
        assert_eq!(after_result.try_recv().unwrap(), PaneInputOutcome::Unknown);
    }

    #[test]
    fn native_input_acceptance_requires_a_conclusive_receipt() {
        let success = |value| Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Control(value)),
            error: None,
            failure: None,
        };
        assert_eq!(
            input_outcome(success(json!({
                "accepted": true, "write_id": 1, "semantics": "queued_once_no_replay"
            }))),
            PaneInputOutcome::Accepted
        );
        assert_eq!(
            input_outcome(success(json!({
                "accepted": true, "semantics": "queued_once_no_replay"
            }))),
            PaneInputOutcome::Unknown
        );
        assert_eq!(
            input_outcome(success(json!({
                "accepted": true, "write_id": null, "semantics": "queued_once_no_replay"
            }))),
            PaneInputOutcome::NoBytes
        );
        assert_eq!(
            input_outcome(success(json!({
                "accepted": false, "write_id": null, "semantics": "execution_completed"
            }))),
            PaneInputOutcome::Rejected
        );
        let failure = |failure| Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("native request failed".to_owned()),
            failure,
        };
        assert_eq!(input_outcome(failure(None)), PaneInputOutcome::Unknown);
        for (outcome, expected) in [
            (RequestOutcome::NotDispatched, PaneInputOutcome::Rejected),
            (RequestOutcome::Unknown, PaneInputOutcome::Unknown),
        ] {
            assert_eq!(
                input_outcome(failure(Some(RequestFailure::SessionClosing { outcome }))),
                expected
            );
        }
    }
}
