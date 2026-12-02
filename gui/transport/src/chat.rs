use super::{Config, HostPin, MAX_METADATA, SessionFence, UserIdentity, exchange, prepare};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Operation, Payload, SessionInfo,
    channels::{ChannelCursor, ChannelId, ChannelRequest, ChannelResponse, MAX_PAGE_LIMIT},
};
use std::time::Duration;
use tokio::time::timeout;

const CHANNEL_PAGE_LIMIT: u16 = 32;

/// One channel in a selected workspace; only its opaque ID selects history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelEntry {
    /// Exact owning workspace ID.
    pub workspace_id: String,
    /// Exact channel ID in the selected session.
    pub id: ChannelId,
    /// Display name, not a selector.
    pub name: String,
    /// Whether this is a direct channel.
    pub direct: bool,
}

/// A bounded page of channels ordered by opaque ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelPage {
    /// Channels in the requested workspace only.
    pub channels: Vec<ChannelEntry>,
    /// Exclusive continuation for another page in the same workspace.
    pub next_after: Option<ChannelId>,
}

/// Which retained posts to read in one channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryBound {
    /// Read the newest page.
    Latest,
    /// Read older posts, excluding this nonzero post sequence and newer posts.
    Before(u64),
    /// Read newer posts, excluding this post sequence and older posts.
    After(u64),
}

/// Display data for one retained post, without host paths or attachment contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageEntry {
    /// Author display name recorded at commit time.
    pub author: String,
    /// Exact original UTF-8 body.
    pub text: String,
    /// Monotonic post sequence within the channel.
    pub sequence: u64,
    /// One display label for each attachment; no attachment is opened.
    pub attachments: Vec<String>,
}

/// One bounded history snapshot; obtaining it does not mark the channel read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPage {
    /// Retained posts in ascending sequence order, even when paging backwards.
    pub messages: Vec<MessageEntry>,
    /// Exclusive bound for the next older page, if any.
    pub next_before: Option<u64>,
    /// Exclusive bound for the next newer page, if any.
    pub next_after: Option<u64>,
    /// Change position in the same snapshot, distinct from a post or read position.
    pub cursor: ChannelCursor,
}

/// List one page in the exact workspace and live session over pinned SSH.
///
/// Pass a continuation only from a prior page of this workspace and session.
/// The deadline covers connect through detach. Timeout, error or cancellation
/// closes the connection without retrying; no pane view is attached.
pub async fn list_workspace_channels(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    workspace: &str,
    after: Option<ChannelId>,
    deadline: Duration,
) -> Result<ChannelPage> {
    let operation = Operation::Channels {
        request: ChannelRequest::List {
            workspace_id: workspace.to_owned(),
            after,
            limit: CHANNEL_PAGE_LIMIT,
        },
    };
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    let Operation::Channels {
        request: ChannelRequest::List { after, .. },
    } = &operation
    else {
        unreachable!();
    };
    project_channels(response, workspace, after.as_ref())
}

/// Read one page for a channel selected from this exact live session over pinned SSH.
///
/// The deadline covers connect through detach. Timeout, error or cancellation
/// closes the connection without retrying. This neither attaches a pane view,
/// subscribes to changes, nor advances the read position.
pub async fn read_channel_history(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    bound: HistoryBound,
    deadline: Duration,
) -> Result<HistoryPage> {
    let (before, after) = match bound {
        HistoryBound::Latest => (None, None),
        HistoryBound::Before(sequence) => (Some(sequence), None),
        HistoryBound::After(sequence) => (None, Some(sequence)),
    };
    let operation = Operation::Channels {
        request: ChannelRequest::History {
            channel_id: selected.id.clone(),
            before,
            after,
            limit: MAX_PAGE_LIMIT,
            supports_file_attachments: true,
        },
    };
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    project_history(response, &selected.id, bound)
}

async fn read_channels(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    operation: &Operation,
    deadline: Duration,
) -> Result<ChannelResponse> {
    let Operation::Channels { request } = operation else {
        unreachable!();
    };
    request.validate()?;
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
    let (_, payload) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            client.request(operation, MAX_METADATA).await
        }),
    )
    .await
    .context("foreground SSH channel read deadline expired")??;
    match payload {
        Payload::Channels(response) => Ok(response),
        _ => bail!("native channel read returned a non-channel payload"),
    }
}

fn project_channels(
    response: ChannelResponse,
    workspace: &str,
    after: Option<&ChannelId>,
) -> Result<ChannelPage> {
    let ChannelResponse::Listed {
        channels,
        next_after,
    } = response
    else {
        bail!("native channel list returned an unexpected response");
    };
    ensure!(
        channels.len() <= usize::from(CHANNEL_PAGE_LIMIT),
        "native channel list exceeded the requested page size"
    );
    // The native codec validates ID syntax; this binds rows and keyset progress to the request.
    let mut previous = after;
    for channel in &channels {
        ensure!(
            channel.workspace_id == workspace,
            "native channel list returned a channel from another workspace"
        );
        ensure!(
            previous.is_none_or(|id| id < &channel.id),
            "native channel list did not advance in ID order"
        );
        previous = Some(&channel.id);
    }
    ensure!(
        next_after
            .as_ref()
            .is_none_or(|id| channels.last().is_some_and(|last| &last.id == id)),
        "native channel list continuation did not match the page boundary"
    );
    Ok(ChannelPage {
        channels: channels
            .into_iter()
            .map(|channel| ChannelEntry {
                workspace_id: channel.workspace_id,
                id: channel.id,
                name: channel.name,
                direct: channel.direct,
            })
            .collect(),
        next_after,
    })
}

fn project_history(
    response: ChannelResponse,
    channel: &ChannelId,
    bound: HistoryBound,
) -> Result<HistoryPage> {
    let ChannelResponse::History {
        messages,
        next_before,
        next_after,
        cursor,
    } = response
    else {
        bail!("native channel history returned an unexpected response");
    };
    ensure!(
        &cursor.channel_id == channel,
        "native history cursor belongs to a different channel"
    );
    // The native codec bounds both the number of rows and their aggregate content bytes.
    let mut previous = match bound {
        HistoryBound::After(sequence) => sequence,
        _ => 0,
    };
    for entry in &messages {
        let sequence = entry.message.sequence;
        ensure!(
            sequence > previous
                && !matches!(bound, HistoryBound::Before(before) if sequence >= before),
            "native history sequences did not advance in order within the requested bound"
        );
        previous = sequence;
    }
    let first = messages.first().map(|entry| entry.message.sequence);
    let last = messages.last().map(|entry| entry.message.sequence);
    ensure!(
        next_before.is_none_or(|sequence| sequence > 1 && Some(sequence) == first)
            && next_after.is_none_or(|sequence| Some(sequence) == last),
        "native history continuation did not match the page boundary"
    );
    Ok(HistoryPage {
        messages: messages
            .into_iter()
            .map(|entry| MessageEntry {
                author: entry.message.author.display_name,
                text: entry.text,
                sequence: entry.message.sequence,
                attachments: entry
                    .attachments
                    .into_iter()
                    .map(|attachment| {
                        attachment
                            .file
                            .map(|file| file.display_name)
                            .or(attachment.alt_text)
                            .unwrap_or_else(|| "PNG attachment".to_owned())
                    })
                    .collect(),
            })
            .collect(),
        next_before,
        next_after,
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{
        ChannelMessage, ChannelSummary, MembershipMode, MessageId, MessageSummary, Participant,
        ParticipantId, ParticipantKind,
    };

    fn listed(rows: &[(&str, &str)], next_after: Option<&str>) -> ChannelResponse {
        ChannelResponse::Listed {
            channels: rows
                .iter()
                .map(|&(workspace, id)| ChannelSummary {
                    id: ChannelId(id.into()),
                    workspace_id: workspace.into(),
                    name: "Display".into(),
                    membership: MembershipMode::WorkspaceWide,
                    settings: Default::default(),
                    last_sequence: 0,
                    read_through: 0,
                    unread_attention: false,
                    direct: false,
                    role_thread: None,
                })
                .collect(),
            next_after: next_after.map(|id| ChannelId(id.into())),
        }
    }

    #[test]
    fn list_refuses_rows_or_continuations_outside_the_workspace_keyset() {
        let after = ChannelId("a".into());
        let rows = [("workspace", "b"), ("workspace", "c")];
        let page = project_channels(listed(&rows, Some("c")), "workspace", Some(&after)).unwrap();
        assert_eq!(page.next_after, Some(ChannelId("c".into())));
        for (rows, next_after) in [
            (&[("other", "b")][..], Some("b")),
            (&[("workspace", "a")][..], None),
            (&[("workspace", "c"), ("workspace", "b")][..], None),
            (&rows[..], Some("d")),
            (&[][..], Some("b")),
        ] {
            assert!(project_channels(listed(rows, next_after), "workspace", Some(&after)).is_err());
        }
        let ids: Vec<_> = (0..=CHANNEL_PAGE_LIMIT)
            .map(|index| format!("b{index:02}"))
            .collect();
        let rows: Vec<_> = ids.iter().map(|id| ("workspace", id.as_str())).collect();
        assert!(project_channels(listed(&rows, None), "workspace", Some(&after)).is_err());
    }

    fn history(
        channel: &str,
        sequences: &[u64],
        next_before: Option<u64>,
        next_after: Option<u64>,
    ) -> ChannelResponse {
        ChannelResponse::History {
            messages: sequences
                .iter()
                .map(|&sequence| ChannelMessage {
                    message: MessageSummary {
                        id: MessageId(format!("message-{sequence}")),
                        sequence,
                        author: Participant {
                            id: ParticipantId("author-id".into()),
                            kind: ParticipantKind::User,
                            display_name: "Author".into(),
                        },
                        posted_at_ms: 0,
                        intent: Default::default(),
                        mentions: Vec::new(),
                        reply_to: None,
                        attachments: Vec::new(),
                        mention_spans: Vec::new(),
                        source: None,
                        role: None,
                    },
                    text: "Original text".into(),
                    attachments: Vec::new(),
                    current_delegation: None,
                })
                .collect(),
            next_before,
            next_after,
            cursor: ChannelCursor {
                channel_id: ChannelId(channel.into()),
                sequence: 10,
            },
        }
    }

    #[test]
    fn history_refuses_other_channels_and_nonprogressing_pages() {
        let channel = ChannelId("selected".into());
        for bound in [HistoryBound::Before(6), HistoryBound::After(3)] {
            let page = project_history(
                history("selected", &[4, 5], Some(4), Some(5)),
                &channel,
                bound,
            )
            .unwrap();
            assert_eq!((page.next_before, page.next_after), (Some(4), Some(5)));
        }
        for (response, bound) in [
            (history("other", &[], None, None), HistoryBound::Latest),
            (
                history("selected", &[4], None, None),
                HistoryBound::Before(4),
            ),
            (
                history("selected", &[4], None, None),
                HistoryBound::After(4),
            ),
            (
                history("selected", &[4, 4], None, None),
                HistoryBound::Latest,
            ),
            (
                history("selected", &[4, 5], Some(5), None),
                HistoryBound::Latest,
            ),
            (
                history("selected", &[4, 5], None, Some(4)),
                HistoryBound::After(3),
            ),
            (
                history("selected", &[], None, Some(4)),
                HistoryBound::After(3),
            ),
        ] {
            assert!(project_history(response, &channel, bound).is_err());
        }
    }
}
