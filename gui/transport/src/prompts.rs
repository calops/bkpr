use super::{
    AuthorityChanged, Config, HostPin, MAX_METADATA, NativeClient, SessionEntry, SessionFence,
    UserIdentity,
    observer::{read_client_event, watch_registered_with_events},
    prepare,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Operation, Payload,
    roles::{RoleApproval, RoleRequest, RoleResponse},
};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// One exact displayed role approval and the user's decision; never replayed on reconnect.
pub struct RoleDecision {
    /// Original prompt including its requester, holder and decision generation.
    pub approval: RoleApproval,
    /// Whether the user approved the displayed request.
    pub approve: bool,
    /// Completes only after the backend response; loss means the outcome is unconfirmed.
    pub receipt: oneshot::Sender<Result<()>>,
}

/// Watch role approvals for one existing session while the foreground user can answer them.
/// No pane is attached and no input, sizing or clipboard grant is acquired.
/// Dropping the future closes its registered attachment; decisions are never replayed.
pub async fn watch_role_approvals(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionEntry,
    stop: watch::Receiver<bool>,
    updates: mpsc::Sender<Vec<RoleApproval>>,
    mut decisions: mpsc::Receiver<RoleDecision>,
) -> Result<()> {
    ensure!(session.running, "selected role session is not running");
    let daemon_id = session
        .daemon_id
        .as_deref()
        .context("selected role session omitted daemon ID")?;
    let prepared = prepare(
        config,
        pin,
        session.name.clone(),
        Some(SessionFence {
            session_id: &session.session_id,
            daemon_id,
            session_instance_id: None,
        }),
    )?;
    watch_registered_with_events(config, identity, prepared, stop, &updates, async |client, lifetime| {
        ensure!(matches!(request(client, RoleRequest::Activity { eligible: true }).await?, RoleResponse::Activity {}), "missing role activity receipt");
        publish(client, &updates).await?;
        loop {
            let mut event = std::pin::pin!(read_client_event(lifetime));
            loop {
                tokio::select! {
                    biased;
                    decision = decisions.recv() => {
                        let Some(decision) = decision else { return Ok(()) };
                        let prompt = decision.approval;
                        let outcome = request(client, RoleRequest::Decide {
                            request_id: prompt.id,
                            decision_generation: prompt.decision_generation,
                            requester: prompt.requester,
                            expected_holder: prompt.prior_holder.map(|holder| holder.id),
                            approve: decision.approve,
                        }).await.and_then(|response| {
                            ensure!(matches!(response, RoleResponse::Updated { .. }), "unconfirmed role decision");
                            Ok(())
                        });
                        let failed = outcome.is_err();
                        let _ = decision.receipt.send(outcome);
                        if failed {
                            bail!("Role decision unconfirmed. Reconnect before deciding again.");
                        }
                        publish(client, &updates).await?;
                    }
                    event = &mut event => {
                        let event = event?;
                        if event.event == "client_detached" {
                            return Err(AuthorityChanged("role approval attachment retired").into());
                        }
                        if event.role_event()?.is_some() {
                            publish(client, &updates).await?;
                        }
                        break;
                    }
                }
            }
        }
    }).await
}

async fn request(client: &mut NativeClient<'_>, request: RoleRequest) -> Result<RoleResponse> {
    match timeout(
        IO_TIMEOUT,
        client.request(&Operation::Roles { request }, MAX_METADATA),
    )
    .await
    .context("role request deadline expired")??
    {
        Payload::Roles(response) => Ok(response),
        _ => bail!("role request returned an unrelated payload"),
    }
}

async fn publish(
    client: &mut NativeClient<'_>,
    updates: &mpsc::Sender<Vec<RoleApproval>>,
) -> Result<()> {
    let RoleResponse::Snapshot { approvals, .. } =
        request(client, RoleRequest::Snapshot {}).await?
    else {
        bail!("role snapshot returned an unrelated receipt");
    };
    updates
        .send(approvals)
        .await
        .context("role approval presenter closed")
}
