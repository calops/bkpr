use super::{MAX_ACK, NativeClient, control_payload, native_payload};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{ClipboardPending, ClipboardResponse, Operation, PaneRequest};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

/// Cancellation fence for one clipboard decision and its original foreground pane.
#[derive(Clone)]
pub struct ClipboardAccess {
    foreground: Arc<AtomicBool>,
    current: Arc<AtomicBool>,
}

impl ClipboardAccess {
    /// Bind one explicit decision to the original pane's foreground lifetime.
    pub fn new(foreground: Arc<AtomicBool>) -> Self {
        Self {
            foreground,
            current: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether the original pane is foregrounded and this decision has not been revoked.
    pub fn is_current(&self) -> bool {
        self.foreground.load(Ordering::Acquire) && self.current.load(Ordering::Acquire)
    }

    /// Fence any subsequent OS or native-response dispatch for this request.
    pub fn revoke(&self) {
        self.current.store(false, Ordering::Release);
    }
}

/// One response to the exact pending request displayed by the foreground client.
/// Dropping the receipt cancels dispatch where it has not already begun.
pub struct ClipboardDecision {
    /// Original immutable request, including its view and correlation identity.
    pub pending: Arc<ClipboardPending>,
    /// Original pane and request permission, rechecked immediately before native dispatch.
    pub access: ClipboardAccess,
    /// Exact MIME bytes or an explicit failure; remembered permissions are not supported.
    pub response: ClipboardResponse,
    /// Backend acceptance, not evidence that the application consumed clipboard contents.
    pub receipt: oneshot::Sender<Result<()>>,
}

/// Bounded decision admission and the latest clipboard request for one pane watch.
pub struct ClipboardSender {
    pending: watch::Receiver<Option<Arc<ClipboardPending>>>,
    decisions: mpsc::Sender<ClipboardDecision>,
}

/// Clipboard worker bound by the pane watcher to its existing view, never another attachment.
pub struct ClipboardReceiver {
    /// Latest pending request metadata published by this receiver's pane watcher.
    pub(super) pending: watch::Sender<Option<Arc<ClipboardPending>>>,
    decisions: mpsc::Receiver<ClipboardDecision>,
}

/// Create a capacity-one clipboard decision queue independently of keyboard input grants.
pub fn clipboard_channel() -> (ClipboardSender, ClipboardReceiver) {
    let (publish, pending) = watch::channel(None);
    let (decisions, incoming) = mpsc::channel(1);
    (
        ClipboardSender { pending, decisions },
        ClipboardReceiver {
            pending: publish,
            decisions: incoming,
        },
    )
}

impl ClipboardSender {
    /// Subscribe to current metadata; `None` withdraws an expired or answered prompt.
    pub fn pending(&self) -> watch::Receiver<Option<Arc<ClipboardPending>>> {
        self.pending.clone()
    }

    /// Admit one deliberate response without blocking. Admission is not backend acceptance.
    pub fn try_send(&self, decision: ClipboardDecision) -> Result<()> {
        ensure!(
            !decision.response.remember,
            "remembered clipboard grants are unavailable"
        );
        ensure!(
            decision.access.is_current(),
            "clipboard decision was revoked"
        );
        ensure!(
            matches_pending(&self.pending.borrow(), &decision.pending),
            "clipboard request is no longer available"
        );
        self.decisions
            .try_send(decision)
            .map_err(|_| anyhow::anyhow!("clipboard decision queue is unavailable"))
    }
}

/// Match the original view, correlation identity and complete immutable request body.
pub(super) fn matches_pending(
    current: &Option<Arc<ClipboardPending>>,
    expected: &ClipboardPending,
) -> bool {
    current.as_ref().is_some_and(|current| {
        current.view_id == expected.view_id
            && current.request_id == expected.request_id
            && current.request == expected.request
    })
}

impl ClipboardReceiver {
    /// Dispatch exact live decisions once; an ambiguous native response retires the attachment.
    pub(super) async fn run(
        mut self,
        mut client: NativeClient<'_>,
        pane_id: &str,
        view_id: &str,
    ) -> Result<()> {
        let mut answered = None;
        while let Some(decision) = self.decisions.recv().await {
            let ClipboardDecision {
                pending,
                access,
                response,
                receipt,
            } = decision;
            let mut dispatched = false;
            let outcome = async {
                ensure!(
                    pending.view_id == view_id,
                    "clipboard response targets a different view"
                );
                ensure!(
                    answered.as_ref() != Some(&pending.request_id),
                    "clipboard response was already dispatched"
                );
                let operation = Operation::Pane {
                    pane_id: pane_id.to_owned(),
                    request: PaneRequest::Clipboard {
                        view_id: view_id.to_owned(),
                        request_id: pending.request_id.clone(),
                        response,
                    },
                };
                let response = timeout(
                    Duration::from_secs(10),
                    client.request_response(&operation, MAX_ACK, || {
                        ensure!(
                            !receipt.is_closed(),
                            "clipboard decision canceled before dispatch"
                        );
                        ensure!(
                            access.is_current(),
                            "clipboard access revoked before dispatch"
                        );
                        ensure!(
                            matches_pending(&self.pending.borrow(), &pending),
                            "clipboard request withdrawn before dispatch"
                        );
                        dispatched = true;
                        Ok(())
                    }),
                )
                .await
                .context("clipboard response deadline expired")??;
                ensure!(
                    control_payload(native_payload(response)?)?["accepted"].as_bool() == Some(true),
                    "unconfirmed clipboard response"
                );
                Ok(())
            }
            .await;
            if dispatched {
                answered = Some(pending.request_id.clone());
            }
            let unconfirmed = dispatched && outcome.is_err();
            let _ = receipt.send(outcome);
            if unconfirmed {
                bail!("Clipboard response unconfirmed. Nothing was retried.");
            }
        }
        bail!("clipboard consent consumer closed")
    }
}
