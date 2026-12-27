use super::{
    Config, ExecCommand, ExecExit, HostPin, PaneCatalog, SessionEntry, SshExec, UserIdentity,
    catalog::collect_exec_output, list_existing_panes, list_existing_sessions, open_exec,
    prepare_exec, validate_identity,
};
use anyhow::{Result, ensure};
use bkpr_protocol::{
    NotificationPage, NotificationQuery, NotificationRequest, NotificationScope,
    NotificationSource, Operation, PROTOCOL_VERSION, Payload, PushDestinationInfo,
    PushDestinationPage, PushDiagnostics, PushEndpointPolicy, PushEnrollmentReceipt,
    PushMutationReceipt, PushPublicKey, PushRequest, PushRevision, PushSubscription, Request,
    Response,
    channels::{ChannelId, MessageId},
};
use serde::de::DeserializeOwned;
use std::{cell::Cell, fmt, future::Future, time::Duration};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);

/// Redacted failure from the foreground notification management exchange.
#[derive(Debug)]
pub enum PushHostError {
    /// The pinned SSH authority was rejected before dispatch.
    Authority,
    /// The installed remote executable does not support the helper.
    Unsupported,
    /// The helper could not obtain a verified reply for a read or a pre-dispatch failure.
    Unavailable,
    /// The host did not report success. Refresh before deciding whether to make a new mutation.
    Rejected,
    /// An admitted write may have committed; never replay it automatically.
    Unknown,
}

impl fmt::Display for PushHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Authority => "Pinned SSH host or account could not be verified.",
            Self::Unsupported => "This host needs a Bkpr version with mobile notification management.",
            Self::Unavailable => "Host notifications are unavailable.",
            Self::Rejected => "The host did not accept the notification request. View paired devices before trying again.",
            Self::Unknown => "Host change unconfirmed. View paired devices before trying again.",
        })
    }
}

impl std::error::Error for PushHostError {}

/// One pinned SSH enrollment used for finite host notification requests, never session attach.
pub struct HostPush<'a> {
    config: &'a Config,
    pin: &'a HostPin,
    identity: &'a UserIdentity,
}

impl<'a> HostPush<'a> {
    /// Retain the selected endpoint and credentials; construction performs no I/O.
    pub fn new(config: &'a Config, pin: &'a HostPin, identity: &'a UserIdentity) -> Self {
        Self {
            config,
            pin,
            identity,
        }
    }

    /// Retrieve the host's public application-server key before registering a distributor.
    pub async fn public_key(&self) -> Result<String> {
        let key: PushPublicKey = self.push(PushRequest::PublicKey {}, false).await?;
        ensure!(
            key.public_key.len() == 87
                && key
                    .public_key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            PushHostError::Unavailable
        );
        Ok(key.public_key)
    }

    /// List current and retained generations without returning subscription capability material.
    pub async fn list(&self) -> Result<Vec<PushDestinationInfo>> {
        Ok(self.list_with_capabilities().await?.0)
    }

    /// List destinations and whether the host understands aggregate-aware requests.
    /// The capability comes from the backend response; a rejected, unsupported or
    /// unavailable optimistic probe retries the legacy read once, while authority
    /// failures are never retried.
    pub async fn list_with_capabilities(&self) -> Result<(Vec<PushDestinationInfo>, bool)> {
        list_with_capability_probe(|supports_all_idle| {
            let host = self;
            async move {
                host.push(PushRequest::List { supports_all_idle }, false)
                    .await
            }
        })
        .await
    }

    /// Read bounded provider outcomes without subscription secrets or implying device delivery.
    pub async fn diagnostics(&self) -> Result<PushDiagnostics> {
        let diagnostics: PushDiagnostics = self.push(PushRequest::Diagnostics {}, false).await?;
        ensure!(
            diagnostics.retained_limit <= 128
                && diagnostics.jobs.len() <= usize::from(diagnostics.retained_limit)
                && !diagnostics.acceptance_is_delivery,
            PushHostError::Unavailable
        );
        Ok(diagnostics)
    }

    /// Admit one encrypted challenge; acceptance does not activate the destination.
    pub async fn enroll(
        &self,
        request_id: String,
        subscription: PushSubscription,
        policy: PushEndpointPolicy,
        replaces: Option<PushRevision>,
        device_label: String,
    ) -> Result<PushEnrollmentReceipt> {
        let (_, supports_all_idle) = self.list_with_capabilities().await?;
        let receipt: PushEnrollmentReceipt = self
            .push(
                PushRequest::Enroll {
                    request_id,
                    subscription,
                    policy,
                    scope: NotificationScope::default(),
                    kinds: enrollment_kinds(supports_all_idle),
                    replaces,
                    device_label: Some(device_label),
                },
                true,
            )
            .await?;
        ensure!(
            receipt.state == "pending"
                && receipt.challenge_expires_at_ms != 0
                && PushRequest::Revoke {
                    destination_id: receipt.destination_id.clone(),
                    generation: receipt.generation
                }
                .validate()
                .is_ok(),
            PushHostError::Unknown
        );
        Ok(receipt)
    }

    /// Confirm only the matched pending generation with its decrypted challenge nonce.
    pub async fn confirm(&self, revision: PushRevision, nonce: String) -> Result<()> {
        self.change(
            PushRequest::Confirm {
                destination_id: revision.destination_id.clone(),
                generation: revision.generation,
                nonce,
            },
            revision,
            "active",
        )
        .await
    }

    /// Revoke the selected generation once. This cannot retract an admitted provider dispatch.
    pub async fn revoke(&self, revision: PushRevision) -> Result<()> {
        self.change(
            PushRequest::Revoke {
                destination_id: revision.destination_id.clone(),
                generation: revision.generation,
            },
            revision,
            "revoked",
        )
        .await
    }

    async fn change(
        &self,
        request: PushRequest,
        revision: PushRevision,
        state: &str,
    ) -> Result<()> {
        let receipt: PushMutationReceipt = self.push(request, true).await?;
        ensure!(
            receipt.destination_id == revision.destination_id
                && receipt.generation == revision.generation
                && receipt.state == state,
            PushHostError::Unknown
        );
        Ok(())
    }

    async fn push<T: DeserializeOwned>(&self, request: PushRequest, mutation: bool) -> Result<T> {
        self.request(
            NotificationRequest::Push {
                request: Box::new(request),
            },
            mutation,
        )
        .await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        request: NotificationRequest,
        mutation: bool,
    ) -> Result<T> {
        request.validate().map_err(|_| PushHostError::Rejected)?;
        let request = serde_json::to_vec(&Request::new(Operation::Notifications { request }))
            .map_err(|_| PushHostError::Rejected)?;
        let exec = prepare_exec(self.config, self.pin, ExecCommand::Notifications)
            .map_err(|_| PushHostError::Unavailable)?;
        let writing = Cell::new(false);
        let outcome = timeout(DEADLINE, async {
            let SshExec {
                mut channel,
                owned: _owned,
                ssh: _ssh,
            } = open_exec(self.config, self.identity, exec, None).await?;
            writing.set(true);
            channel.data(request.as_slice()).await?;
            channel.eof().await?;
            let stdout =
                collect_exec_output(ExecCommand::Notifications, async || channel.wait().await)
                    .await?;
            decode_reply(&stdout, mutation)
        })
        .await;
        match outcome {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(err)) if err.is::<super::AuthorityChanged>() => {
                Err(PushHostError::Authority.into())
            }
            Ok(Err(err))
                if err
                    .downcast_ref::<ExecExit>()
                    .is_some_and(|exit| exit.0 == 2) =>
            {
                Err(PushHostError::Unsupported.into())
            }
            Ok(Err(err)) if err.is::<PushHostError>() => Err(err),
            _ if writing.get() && mutation => Err(PushHostError::Unknown.into()),
            _ => Err(PushHostError::Unavailable.into()),
        }
    }
}

fn decode_reply<T: DeserializeOwned>(stdout: &[u8], mutation: bool) -> Result<T> {
    let response: Response = serde_json::from_slice(stdout)?;
    ensure!(
        response.version == PROTOCOL_VERSION,
        "host response version mismatch"
    );
    if !response.ok {
        // The native failure envelope does not establish that storage was untouched.
        return Err(if mutation {
            PushHostError::Unknown
        } else {
            PushHostError::Rejected
        }
        .into());
    }
    ensure!(
        response.error.is_none() && response.failure.is_none(),
        "contradictory host receipt"
    );
    let Some(Payload::Control(value)) = response.result else {
        anyhow::bail!("host response omitted its payload");
    };
    Ok(serde_json::from_value(value)?)
}

/// Create an unpredictable per-enrollment deduplication key without credentials or network I/O.
pub fn new_push_request_id() -> Result<String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| PushHostError::Unavailable)?;
    Ok(format!("android-{:032x}", u128::from_ne_bytes(random)))
}

// Capability negotiation is a read-only probe: retry the legacy list once on
// helper/backend failures (Unavailable, Unsupported or Rejected). Authority and
// ambiguous failures are final.
fn capability_probe_can_fallback(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<PushHostError>(),
        Some(PushHostError::Unavailable | PushHostError::Unsupported | PushHostError::Rejected)
    )
}

async fn list_with_capability_probe<F, Fut>(
    mut request: F,
) -> Result<(Vec<PushDestinationInfo>, bool)>
where
    F: FnMut(bool) -> Fut,
    Fut: Future<Output = Result<PushDestinationPage>>,
{
    let page = match request(true).await {
        Ok(page) => page,
        Err(error) if capability_probe_can_fallback(&error) => request(false).await?,
        Err(error) => return Err(error),
    };
    validate_destination_page(page)
}

fn validate_destination_page(
    page: PushDestinationPage,
) -> Result<(Vec<PushDestinationInfo>, bool)> {
    ensure!(
        page.retained_limit <= 128 && page.destinations.len() <= usize::from(page.retained_limit),
        PushHostError::Unavailable
    );
    for (index, row) in page.destinations.iter().enumerate() {
        ensure!(
            PushRequest::Revoke {
                destination_id: row.destination_id.clone(),
                generation: row.generation
            }
            .validate()
            .is_ok()
                && matches!(
                    row.state.as_str(),
                    "pending" | "active" | "revoked" | "expired"
                )
                && row
                    .device_label
                    .as_ref()
                    .is_none_or(|label| label.len() <= 160 && !label.chars().any(char::is_control))
                && !page.destinations[..index]
                    .iter()
                    .any(|previous| previous.destination_id == row.destination_id
                        && previous.generation == row.generation),
            PushHostError::Unavailable
        );
    }
    Ok((page.destinations, page.supports_all_idle))
}

fn enrollment_kinds(supports_all_idle: bool) -> Vec<bkpr_protocol::NotificationKind> {
    let mut kinds = bkpr_protocol::NotificationPolicy::default().kinds;
    if !supports_all_idle {
        kinds.retain(|kind| *kind != bkpr_protocol::NotificationKind::AllIdle);
    }
    kinds
}

/// Verified destination for an explicit notification tap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationDestination {
    /// Chat-message notification: open workspace chat on the owning channel/message.
    Chat {
        /// Owning workspace identity.
        workspace_id: String,
        /// Owning channel identity.
        channel_id: ChannelId,
        /// Original committed message identity.
        message_id: MessageId,
        /// Committed message sequence in its channel.
        sequence: u64,
    },
    /// Pane notification: open the owning workspace view.
    Workspace {
        /// Authoritative workspace identity when known.
        workspace_id: Option<String>,
    },
}

impl NotificationDestination {
    /// Workspace identity carried by either destination.
    pub fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::Chat { workspace_id, .. } => Some(workspace_id),
            Self::Workspace { workspace_id } => workspace_id.as_deref(),
        }
    }
}

/// Resolve an explicit notification tap only to its original still-running session instance.
/// No terminal scene, pane view, input grant or background work is admitted by this lookup.
pub async fn notification_catalog(
    host: HostPush<'_>,
    device_label: &str,
    confirmed: &PushRevision,
    store_id: &str,
    session_id: &str,
    notification_id: &str,
) -> Result<(Vec<SessionEntry>, PaneCatalog, NotificationDestination)> {
    validate_identity(store_id, "notification store ID")?;
    validate_identity(session_id, "notification session ID")?;
    validate_identity(notification_id, "notification ID")?;
    timeout(DEADLINE, async {
        let (destinations, supports_all_idle) = host.list_with_capabilities().await?;
        ensure!(
            matches_confirmed_destination(&destinations, device_label, confirmed),
            "notification pairing is not uniquely active"
        );
        let page: NotificationPage = host
            .request(
                NotificationRequest::Inspect {
                    query: NotificationQuery {
                        scope: NotificationScope {
                            session_id: Some(session_id.into()),
                            ..Default::default()
                        },
                        include_channel_attention: true,
                        include_session_aggregates: supports_all_idle,
                        ..Default::default()
                    },
                    after: None,
                },
                false,
            )
            .await?;
        let notification = tap_record(&page, store_id, session_id, notification_id)?;
        let destination = notification_destination(notification);
        let session = notification.source.session();
        let sessions =
            list_existing_sessions(host.config, host.pin, host.identity, DEADLINE).await?;
        let selected = sessions
            .iter()
            .find(|row| {
                row.running
                    && row.session_id == session.session_id
                    && row.name == session.name
                    && row.daemon_id.as_deref() == Some(session.daemon_id.as_str())
            })
            .ok_or_else(|| anyhow::anyhow!("notification session is retired"))?;
        let panes = list_existing_panes(
            host.config,
            host.pin,
            host.identity,
            selected,
            Some(&session.session_instance_id),
            DEADLINE,
        )
        .await?;
        ensure!(
            &panes.session == session,
            "notification session was replaced"
        );
        Ok((sessions, panes, destination))
    })
    .await?
}

fn notification_destination(notification: &bkpr_protocol::Notification) -> NotificationDestination {
    match &notification.source {
        NotificationSource::Channel(source) => NotificationDestination::Chat {
            workspace_id: source.workspace_id.clone(),
            channel_id: source.channel_id.clone(),
            message_id: source.message_id.clone(),
            sequence: source.sequence,
        },
        NotificationSource::Pane(source) => NotificationDestination::Workspace {
            workspace_id: source.workspace_id.clone(),
        },
        NotificationSource::Session(_) => NotificationDestination::Workspace { workspace_id: None },
    }
}

fn matches_confirmed_destination(
    destinations: &[PushDestinationInfo],
    device_label: &str,
    confirmed: &PushRevision,
) -> bool {
    let mut active = destinations
        .iter()
        .filter(|row| row.device_label.as_deref() == Some(device_label) && row.state == "active");
    active.next().is_some_and(|row| {
        row.destination_id == confirmed.destination_id
            && row.subscription_generation.unwrap_or(row.generation) == confirmed.generation
            && confirmed.generation <= row.generation
    }) && active.next().is_none()
}

fn tap_record<'a>(
    page: &'a NotificationPage,
    store_id: &str,
    session_id: &str,
    notification_id: &str,
) -> Result<&'a bkpr_protocol::Notification> {
    page.cursor.validate()?;
    ensure!(
        page.cursor.store_id == store_id
            && page.notifications.len() <= usize::from(bkpr_protocol::MAX_NOTIFICATION_LIMIT),
        "notification store or page mismatch"
    );
    let mut exact = page
        .notifications
        .iter()
        .filter(|notification| notification.id == notification_id);
    let notification = exact
        .next()
        .ok_or_else(|| anyhow::anyhow!("notification record is no longer available"))?;
    ensure!(
        exact.next().is_none() && notification.source.session().session_id == session_id,
        "notification source is ambiguous"
    );
    notification.validate()?;
    Ok(notification)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        HarnessKind, Notification, NotificationCursor, NotificationHealth, NotificationKind,
        NotificationSource, PaneNotificationSource, ProcessIdentity, SessionInfo,
    };

    fn probe_page(supports_all_idle: bool) -> PushDestinationPage {
        PushDestinationPage {
            destinations: Vec::new(),
            retained_limit: 128,
            supports_all_idle,
        }
    }

    #[test]
    fn enrollment_filters_follow_negotiated_aggregate_support() {
        assert_eq!(
            enrollment_kinds(true),
            [
                NotificationKind::Attention,
                NotificationKind::Error,
                NotificationKind::AllIdle
            ]
        );
        assert_eq!(
            enrollment_kinds(false),
            [NotificationKind::Attention, NotificationKind::Error]
        );
    }

    #[tokio::test]
    async fn rejected_extended_list_retries_legacy_and_reports_false_capability() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (destinations, supports_all_idle) = list_with_capability_probe(|probe| {
            calls.borrow_mut().push(probe);
            std::future::ready(if probe {
                Err(PushHostError::Rejected.into())
            } else {
                let legacy = serde_json::json!({
                    "destinations": [],
                    "retained_limit": 128
                });
                Ok(serde_json::from_value(legacy).unwrap())
            })
        })
        .await
        .unwrap();
        assert!(destinations.is_empty());
        assert!(!supports_all_idle);
        assert_eq!(*calls.borrow(), [true, false]);
        assert!(!enrollment_kinds(supports_all_idle).contains(&NotificationKind::AllIdle));
    }

    #[tokio::test]
    async fn unavailable_and_unsupported_probes_retry_legacy() {
        for unsupported in [false, true] {
            let calls = std::cell::RefCell::new(Vec::new());
            let (_, supports_all_idle) = list_with_capability_probe(|probe| {
                calls.borrow_mut().push(probe);
                std::future::ready(if probe {
                    Err(if unsupported {
                        PushHostError::Unsupported
                    } else {
                        PushHostError::Unavailable
                    }
                    .into())
                } else {
                    Ok(probe_page(true))
                })
            })
            .await
            .unwrap();
            assert!(supports_all_idle);
            assert_eq!(*calls.borrow(), [true, false]);
        }
    }

    #[tokio::test]
    async fn daemon_confirmed_capability_is_preserved_without_fallback() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (_, supports_all_idle) = list_with_capability_probe(|probe| {
            calls.borrow_mut().push(probe);
            std::future::ready(Ok(probe_page(true)))
        })
        .await
        .unwrap();
        assert!(supports_all_idle);
        assert_eq!(*calls.borrow(), [true]);
    }

    #[tokio::test]
    async fn successful_extended_probe_without_response_flag_reports_false() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (_, supports_all_idle) = list_with_capability_probe(|probe| {
            calls.borrow_mut().push(probe);
            std::future::ready(Ok(serde_json::from_value(serde_json::json!({
                "destinations": [],
                "retained_limit": 128
            }))
            .unwrap()))
        })
        .await
        .unwrap();
        assert!(!supports_all_idle);
        assert_eq!(*calls.borrow(), [true]);
    }

    #[tokio::test]
    async fn authority_and_unknown_probe_failures_are_not_retried() {
        let calls = std::cell::RefCell::new(Vec::new());
        let error = list_with_capability_probe(|probe| {
            calls.borrow_mut().push(probe);
            std::future::ready(Err(PushHostError::Authority.into()))
        })
        .await
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(PushHostError::Authority)
        ));
        assert_eq!(*calls.borrow(), [true]);
        assert!(!capability_probe_can_fallback(
            &PushHostError::Unknown.into()
        ));
        assert!(capability_probe_can_fallback(
            &PushHostError::Rejected.into()
        ));
    }

    #[tokio::test]
    async fn legacy_probe_failure_propagates_unchanged() {
        for legacy_authority in [false, true] {
            let calls = std::cell::RefCell::new(Vec::new());
            let error = list_with_capability_probe(|probe| {
                calls.borrow_mut().push(probe);
                std::future::ready(if probe {
                    Err(PushHostError::Rejected.into())
                } else if legacy_authority {
                    Err(PushHostError::Authority.into())
                } else {
                    Err(PushHostError::Rejected.into())
                })
            })
            .await
            .unwrap_err();
            assert_eq!(
                matches!(error.downcast_ref(), Some(PushHostError::Authority)),
                legacy_authority
            );
            assert_eq!(
                matches!(error.downcast_ref(), Some(PushHostError::Rejected)),
                !legacy_authority
            );
            assert_eq!(*calls.borrow(), [true, false]);
        }
    }

    #[test]
    fn legacy_destination_page_without_capability_flag_never_claims_aggregate_support() {
        let response = serde_json::to_vec(&Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(Payload::Control(serde_json::json!({
                "destinations": [],
                "retained_limit": 128
            }))),
            error: None,
            failure: None,
        })
        .unwrap();
        let page: PushDestinationPage = decode_reply(&response, false).unwrap();
        assert!(!page.supports_all_idle);
    }

    #[test]
    fn a_failed_exchange_never_discloses_diagnostics_or_proves_no_mutation() {
        let response = serde_json::to_vec(&Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("private endpoint".into()),
            failure: None,
        })
        .unwrap();
        let mutation = decode_reply::<PushMutationReceipt>(&response, true).unwrap_err();
        assert!(matches!(
            mutation.downcast_ref(),
            Some(PushHostError::Unknown)
        ));
        assert!(!format!("{mutation:#}").contains("private endpoint"));
        let read = decode_reply::<PushDestinationPage>(&response, false).unwrap_err();
        assert!(matches!(read.downcast_ref(), Some(PushHostError::Rejected)));
    }

    #[test]
    fn tap_accepts_filter_revisions_but_not_rotated_subscriptions() {
        let confirmed = PushRevision {
            destination_id: "phone".into(),
            generation: 1,
        };
        let mut active = PushDestinationInfo {
            destination_id: confirmed.destination_id.clone(),
            generation: 3,
            subscription_generation: Some(1),
            state: "active".into(),
            challenge_expires_at_ms: 0,
            dropped_jobs: 0,
            device_label: Some("this handset".into()),
            scope: None,
            kinds: None,
            enabled: None,
        };
        let matches = |rows: &[PushDestinationInfo]| {
            matches_confirmed_destination(rows, "this handset", &confirmed)
        };
        assert!(matches(std::slice::from_ref(&active)));
        assert!(!matches(&[active.clone(), active.clone()]));
        active.subscription_generation = None;
        assert!(!matches(std::slice::from_ref(&active)));
        active.generation = confirmed.generation;
        assert!(matches(std::slice::from_ref(&active)));
        active.state = "revoked".into();
        assert!(!matches(std::slice::from_ref(&active)));
    }

    #[test]
    fn notification_destination_routes_chat_attention_versus_pane_workspace() {
        let channel = bkpr_protocol::Notification {
            sequence: 2,
            id: "channel-notification".into(),
            source: NotificationSource::Channel(bkpr_protocol::ChannelNotificationSource {
                session: SessionInfo {
                    name: "fixture".into(),
                    session_id: "session".into(),
                    daemon_id: "daemon".into(),
                    session_instance_id: "instance".into(),
                },
                workspace_id: "workspace".into(),
                channel_id: ChannelId("channel".into()),
                message_id: MessageId("message".into()),
                sequence: 9,
                intent: bkpr_protocol::ChannelAttentionKind::Question,
            }),
            kind: bkpr_protocol::NotificationKind::Attention,
            attention_kind: None,
            observed_at_ms: 1,
            expires_at_ms: 2,
        };
        assert_eq!(
            notification_destination(&channel),
            NotificationDestination::Chat {
                workspace_id: "workspace".into(),
                channel_id: ChannelId("channel".into()),
                message_id: MessageId("message".into()),
                sequence: 9,
            }
        );
        assert_eq!(
            notification_destination(&channel).workspace_id(),
            Some("workspace")
        );
        let pane = Notification {
            sequence: 1,
            id: "pane-notification".into(),
            source: NotificationSource::Pane(PaneNotificationSource {
                session: SessionInfo {
                    name: "fixture".into(),
                    session_id: "session".into(),
                    daemon_id: "daemon".into(),
                    session_instance_id: "instance".into(),
                },
                workspace_id: None,
                window_id: None,
                pane_id: "pane".into(),
                harness: HarnessKind::Omp,
                process: ProcessIdentity {
                    pid: 7,
                    birth: "birth".into(),
                },
                launch_id: None,
                binding_generation: None,
            }),
            kind: NotificationKind::Done,
            attention_kind: None,
            observed_at_ms: 1,
            expires_at_ms: 2,
        };
        assert_eq!(
            notification_destination(&pane),
            NotificationDestination::Workspace { workspace_id: None }
        );
        assert_eq!(notification_destination(&pane).workspace_id(), None);
    }

    #[test]
    fn tap_requires_one_record_in_its_original_host_store_and_session() {
        let record = Notification {
            sequence: 1,
            id: "notification-1".into(),
            source: NotificationSource::Pane(PaneNotificationSource {
                session: SessionInfo {
                    name: "same-label".into(),
                    session_id: "session-a".into(),
                    daemon_id: "host-incarnation".into(),
                    session_instance_id: "original-session-runtime".into(),
                },
                workspace_id: Some("workspace-a".into()),
                window_id: Some("window-a".into()),
                pane_id: "pane-a".into(),
                harness: HarnessKind::Omp,
                process: ProcessIdentity {
                    pid: 7,
                    birth: "birth".into(),
                },
                launch_id: None,
                binding_generation: None,
            }),
            kind: NotificationKind::Done,
            attention_kind: None,
            observed_at_ms: 1,
            expires_at_ms: 2,
        };
        let mut page = NotificationPage {
            notifications: vec![record.clone()],
            cursor: NotificationCursor {
                store_id: "original-store".into(),
                sequence: 1,
                loss_generation: 0,
            },
            gap: false,
            has_more: false,
            health: NotificationHealth {
                healthy: true,
                error: None,
                dropped_observations: 0,
                retained: 1,
            },
        };
        assert_eq!(
            tap_record(&page, "original-store", "session-a", "notification-1").unwrap(),
            &record
        );
        assert!(tap_record(&page, "different-store", "session-a", "notification-1").is_err());
        assert!(tap_record(&page, "original-store", "session-b", "notification-1").is_err());
        assert!(tap_record(&page, "original-store", "session-a", "retired").is_err());
        page.notifications.push(record);
        assert!(tap_record(&page, "original-store", "session-a", "notification-1").is_err());

        let aggregate = Notification {
            sequence: 2,
            id: "aggregate-2".into(),
            source: NotificationSource::Session(bkpr_protocol::SessionNotificationSource {
                session: SessionInfo {
                    name: "same-label".into(),
                    session_id: "session-a".into(),
                    daemon_id: "host-incarnation".into(),
                    session_instance_id: "original-session-runtime".into(),
                },
            }),
            kind: NotificationKind::AllIdle,
            attention_kind: None,
            observed_at_ms: 1,
            expires_at_ms: 2,
        };
        page.notifications = vec![aggregate.clone()];
        page.cursor.sequence = 2;
        assert_eq!(
            tap_record(&page, "original-store", "session-a", "aggregate-2").unwrap(),
            &aggregate
        );
        assert_eq!(
            notification_destination(&aggregate),
            NotificationDestination::Workspace { workspace_id: None }
        );
    }
}
