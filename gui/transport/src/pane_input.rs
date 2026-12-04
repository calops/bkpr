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
    /// Enable application input after observing a projected, running pane.
    Enable,
    /// Immediately fence local input and revoke the native view's grant.
    Disable,
    /// Send exact committed UTF-8 bytes, without adding a newline.
    Text(String),
    /// Send a single Enter key press through native terminal encoding.
    Enter,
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
    /// Backpressure: the bounded command queue or priority disable slot is full.
    Full,
    /// The exact pane attachment's input worker is gone.
    Closed,
    /// Text or Enter was submitted without a confirmed, unfenced grant.
    NotReady,
    /// Text is empty or exceeds the committed-text byte limit.
    InvalidText,
}

impl fmt::Display for PaneInputSubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "pane input queue is full",
            Self::Closed => "pane input attachment closed",
            Self::NotReady => "pane input is not enabled",
            Self::InvalidText => "pane input text must contain 1–16384 UTF-8 bytes",
        })
    }
}

impl std::error::Error for PaneInputSubmitError {}

/// Submit actions to one exact pane watch, never to a replacement attachment.
pub struct PaneInputSender {
    commands: mpsc::Sender<Command>,
    disable: mpsc::Sender<Receipt>,
    gate: watch::Sender<Gate>,
    running: watch::Receiver<bool>,
}

/// Input command consumer, owned by a single pane watch.
pub struct PaneInputReceiver {
    commands: mpsc::Receiver<Command>,
    disable: mpsc::Receiver<Receipt>,
    gate: watch::Sender<Gate>,
    pub(super) running: watch::Sender<bool>,
}

/// Create a bounded input queue and a separate priority slot for revocation.
pub fn pane_input_channel() -> (PaneInputSender, PaneInputReceiver) {
    let (commands, incoming) = mpsc::channel(COMMAND_CAPACITY);
    let (disable, revocations) = mpsc::channel(1);
    let (gate, _) = watch::channel(Gate::default());
    let (running, live) = watch::channel(false);
    (
        PaneInputSender {
            commands,
            disable,
            gate: gate.clone(),
            running: live,
        },
        PaneInputReceiver {
            commands: incoming,
            disable: revocations,
            gate,
            running,
        },
    )
}

impl PaneInputSender {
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
            PaneInput::Enter => Input::Enter,
        };
        if self.commands.is_closed() {
            return Err(Error::Closed);
        }
        let gate = self.gate.borrow();
        if !matches!(kind, Input::Enable) && (!gate.ready || !*self.running.borrow()) {
            return Err(Error::NotReady);
        }
        let permit = self.commands.try_reserve().map_err(submit_error)?;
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
}

impl Receipt {
    fn new() -> (Self, oneshot::Receiver<PaneInputOutcome>) {
        let (reply, result) = oneshot::channel();
        (
            Self {
                reply: Some(reply),
                dispatched: false,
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
                PaneInputOutcome::Unknown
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
    Enter,
}

pub(super) fn pane_view_spec(input: bool) -> ViewSpec {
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
        clipboard: false,
    }
}

impl PaneInputReceiver {
    pub(super) async fn run(
        mut self,
        mut client: NativeClient<'_>,
        pane_id: &str,
        view_id: &str,
    ) -> Result<()> {
        let mut running = self.running.subscribe();
        if running.wait_for(|running| *running).await.is_err() {
            return Ok(());
        }
        let mut armed = false;
        let mut gate = self.gate.subscribe();
        let live = running.clone();
        loop {
            let Command {
                epoch,
                kind,
                mut receipt,
            } = tokio::select! {
                biased;
                _ = running.wait_for(|running| !*running) => break,
                disable = self.disable.recv() => {
                    let Some(receipt) = disable else { break };
                    revoke(&mut client, pane_id, view_id, &mut armed, Some(receipt)).await?;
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
                revoke(&mut client, pane_id, view_id, &mut armed, Some(disable)).await?;
                if self.gate.borrow().epoch != epoch {
                    continue;
                }
            }
            let request = match kind {
                Input::Enable => {
                    if !armed {
                        // Finish the policy exchange before any subsequent revocation.
                        // A missing receipt retires the entire attachment rather than
                        // risk a late Enable after an independently processed Disable.
                        if let Err(error) =
                            change_policy(&mut client, pane_id, view_id, true, Some(&mut receipt))
                                .await
                        {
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
                Input::Text(text) => PaneRequest::Input {
                    view_id: view_id.to_owned(),
                    data: text.into_bytes(),
                },
                Input::Enter => PaneRequest::Key {
                    view_id: view_id.to_owned(),
                    event: KeyEvent {
                        key: "Enter".to_owned(),
                        modifiers: 0,
                        text: String::new(),
                        action: KeyAction::Press,
                        unshifted_codepoint: 0,
                    },
                },
            };
            let operation = Operation::Pane {
                pane_id: pane_id.to_owned(),
                request,
            };
            let response = tokio::select! {
                biased;
                _ = gate.wait_for(|gate| !gate.allows(epoch)) => None,
                _ = running.wait_for(|running| !*running) => None,
                response = timeout(INPUT_TIMEOUT, client.request_response(&operation, MAX_ACK, || {
                    let gate = self.gate.borrow();
                    ensure!(gate.allows(epoch) && *live.borrow(), "pane input fenced before dispatch");
                    receipt.dispatched = true;
                    Ok(())
                })) => Some(response),
            };
            let outcome = match response {
                Some(Ok(Ok(response))) => input_outcome(response),
                _ if receipt.dispatched => PaneInputOutcome::Unknown,
                _ if !self.gate.borrow().allows(epoch) || !*running.borrow() => {
                    PaneInputOutcome::Canceled
                }
                _ => PaneInputOutcome::Rejected,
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
                receipt.finish(outcome);
                if outcome == PaneInputOutcome::Unknown {
                    // Even a confirmed Disable wouldn't make re-enabling this
                    // view safe: the old command could still reach native admission.
                    bail!("native pane input outcome unknown; retiring attachment");
                }
                revoke(&mut client, pane_id, view_id, &mut armed, None).await?;
            } else {
                receipt.finish(outcome);
            }
        }
        revoke(&mut client, pane_id, view_id, &mut armed, None).await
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
    armed: &mut bool,
    mut receipt: Option<Receipt>,
) -> Result<()> {
    let result = if *armed {
        change_policy(client, pane_id, view_id, false, receipt.as_mut()).await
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
    enabled: bool,
    receipt: Option<&mut Receipt>,
) -> Result<()> {
    let operation = Operation::Pane {
        pane_id: pane_id.to_owned(),
        request: PaneRequest::Update {
            view_id: view_id.to_owned(),
            spec: pane_view_spec(enabled),
        },
    };
    let response = timeout(
        INPUT_TIMEOUT,
        client.request_response(&operation, MAX_ACK, || {
            if let Some(receipt) = receipt {
                receipt.dispatched = true;
            }
            Ok(())
        }),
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
        (Some(true), Some("queued_once_no_replay"), Some(serde_json::Value::Null))
        | (Some(false), Some("execution_completed"), Some(serde_json::Value::Null)) => {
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

    #[test]
    fn disable_fences_saturated_queue_and_teardown_resolves_receipts() {
        let (sender, mut receiver) = pane_input_channel();
        let running = sender.running();
        assert!(!*running.borrow());
        assert_eq!(
            sender.try_send(PaneInput::Enter).unwrap_err(),
            PaneInputSubmitError::NotReady
        );
        receiver.running.send_replace(true);
        receiver.gate.send_modify(|gate| gate.ready = true);
        let mut pending = Vec::new();
        for _ in 0..COMMAND_CAPACITY {
            pending.push(sender.try_send(PaneInput::Enter).unwrap());
        }
        assert_eq!(
            sender.try_send(PaneInput::Enter).unwrap_err(),
            PaneInputSubmitError::Full
        );
        let mut disabled = sender.try_send(PaneInput::Disable).unwrap();
        assert_eq!(
            sender.try_send(PaneInput::Disable).unwrap_err(),
            PaneInputSubmitError::Full
        );
        assert_eq!(
            sender.try_send(PaneInput::Enter).unwrap_err(),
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

    #[tokio::test]
    async fn acknowledged_disable_leaves_the_same_running_watch_read_only() {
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
            for enabled in [true, false] {
                let stream = poll_fn(|cx| server_mux.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let mut reply = pin!(confirm_policy(stream, enabled));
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
            let disable = sender.try_send(PaneInput::Disable).unwrap();
            assert_eq!(disable.await.unwrap(), PaneInputOutcome::Disabled);
            assert!(*running.borrow());
            assert!(running.has_changed().is_ok());
            assert_eq!(
                sender.try_send(PaneInput::Enter).unwrap_err(),
                PaneInputSubmitError::NotReady
            );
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

    async fn confirm_policy(stream: yamux::Stream, enabled: bool) {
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
        let Operation::Pane {
            pane_id,
            request: PaneRequest::Update { view_id, spec },
        } = *request
        else {
            panic!("expected exact pane view policy update");
        };
        assert_eq!(pane_id, "pane");
        assert_eq!(view_id, "view");
        assert!(spec.visible);
        assert!(!spec.clipboard && !spec.interactive);
        assert_eq!(spec.input, enabled);
        let mut codec = wire::Codec::new();
        let mut frame = Vec::new();
        let reply = codec
            .encode_response(&Response {
                version: PROTOCOL_VERSION,
                ok: true,
                result: Some(Payload::Control(json!({"updated": true}))),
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
