use super::{
    AuthorityChanged, Config, HostPin, MAX_METADATA, NativeClient, SessionFence, SessionInfo,
    UserIdentity, control_payload, native_payload,
    observer::{read_client_event, watch_registered_with_events},
    prepare,
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    Operation, RequestFailure,
    usage::{MAX_WAIT_MS, UsageCursor, UsageSnapshot},
};
use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

const BUSY_BACKOFF: Duration = Duration::from_millis(25);
const MAX_BUSY_BACKOFF: Duration = Duration::from_secs(1);

/// Subscribe to passive allowances in one exact existing session runtime.
/// No pane, provider request, input, sizing or clipboard authority is acquired.
/// Cancellation closes the registered attachment and bounded delivery applies backpressure.
pub async fn watch_usage(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    stop: watch::Receiver<bool>,
    updates: mpsc::Sender<UsageSnapshot>,
) -> Result<()> {
    let prepared = prepare(
        config,
        pin,
        session.name.clone(),
        Some(SessionFence {
            session_id: &session.session_id,
            daemon_id: &session.daemon_id,
            session_instance_id: Some(&session.session_instance_id),
        }),
    )?;
    watch_registered_with_events(
        config,
        identity,
        prepared,
        stop,
        &updates,
        async |client, lifetime| {
            let subscription = subscribe(client, &updates);
            let detached = async {
                loop {
                    let event = read_client_event(lifetime).await?;
                    if event.event == "client_detached" {
                        return Err::<(), anyhow::Error>(
                            AuthorityChanged("usage attachment retired").into(),
                        );
                    }
                }
            };
            tokio::select! {
                biased;
                result = detached => result,
                result = subscription => result,
            }
        },
    )
    .await
}

async fn subscribe(
    client: &mut NativeClient<'_>,
    updates: &mpsc::Sender<UsageSnapshot>,
) -> Result<()> {
    let mut cursor: Option<UsageCursor> = None;
    let mut backoff = BUSY_BACKOFF;
    loop {
        let response = timeout(
            Duration::from_secs(10),
            client.request_response(
                &Operation::Usage {
                    after: cursor.clone(),
                    wait_ms: if cursor.is_some() { MAX_WAIT_MS } else { 0 },
                },
                MAX_METADATA,
                || Ok(()),
            ),
        )
        .await
        .context("usage subscription deadline expired")??;
        if !response.ok
            && response.result.is_none()
            && matches!(response.failure, Some(RequestFailure::Busy { .. }))
        {
            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2).min(MAX_BUSY_BACKOFF);
            continue;
        }
        backoff = BUSY_BACKOFF;
        let snapshot: UsageSnapshot =
            serde_json::from_value(control_payload(native_payload(response)?)?)
                .context("invalid native usage snapshot")?;
        ensure!(
            !snapshot.instance_id.is_empty(),
            "usage snapshot omitted incarnation"
        );
        for source in &snapshot.sources {
            source.report.validate()?;
        }
        if let Some(previous) = &cursor
            && previous.instance_id == snapshot.instance_id
        {
            ensure!(
                snapshot.revision >= previous.revision,
                "usage revision regressed"
            );
            if snapshot.revision == previous.revision {
                continue;
            }
        }
        cursor = Some(UsageCursor {
            instance_id: snapshot.instance_id.clone(),
            revision: snapshot.revision,
        });
        updates
            .send(snapshot)
            .await
            .context("usage presenter closed")?;
    }
}

#[cfg(test)]
mod tests;
