use super::{
    Config, HostPin, MAX_METADATA, NativeClient, PreparedNative, SessionFence, UserIdentity,
    exchange, observer::watch_registered, prepare,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Operation, Payload, SessionInfo,
    channels::{
        ChannelChangeKind, ChannelCursor, ChannelId, ChannelRequest, ChannelResponse,
        ChannelSubscriptionStatus, MAX_PAGE_LIMIT, MAX_WAIT_MS,
    },
};
use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

const CHANNEL_PAGE_LIMIT: u16 = 32;
const CHANNEL_WATCH_IO_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Read-only updates from one selected channel's foreground watch.
#[derive(Debug)]
pub enum ChannelUpdate {
    /// Replace the current history window with a fresh latest page.
    Snapshot(HistoryPage),
    /// Newly observed posts in ascending sequence order, with no repeats.
    Appended(HistoryPage),
    /// The daemon ended this subscription after any final history updates.
    Closed,
}

/// Observe one exact channel over pinned SSH without opening a pane or marking it read.
///
/// Pass the catalog's exact runtime identity, a channel selected in that session,
/// and a dedicated `mpsc::channel(1)`. The first update is a snapshot; catch-up
/// appends only unseen posts, or replaces the history window after a gap.
/// A true stop signal, a dropped stop sender or a closed update receiver
/// requests bounded detach. Dropping the future immediately closes its socket.
/// A transport error ends the watch without reconnecting.
pub async fn watch_channel(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: &SessionInfo,
    selected: &ChannelEntry,
    stop: watch::Receiver<bool>,
    updates: mpsc::Sender<ChannelUpdate>,
) -> Result<()> {
    ensure!(
        updates.max_capacity() == 1,
        "channel update queue capacity must be one"
    );
    if *stop.borrow() || stop.has_changed().is_err() || updates.is_closed() {
        return Ok(());
    }
    let prepared = prepare_channel_session(config, pin, session)?;
    watch_registered(config, identity, prepared, stop, &updates, async |client| {
        observe_channel(client, &selected.id, &updates).await
    })
    .await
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
    let operation = history_operation(&selected.id, bound, MAX_PAGE_LIMIT);
    let response = read_channels(config, pin, identity, session, &operation, deadline).await?;
    project_history(response, &selected.id, bound)
}

fn history_operation(channel_id: &ChannelId, bound: HistoryBound, limit: u16) -> Operation {
    let (before, after) = match bound {
        HistoryBound::Latest => (None, None),
        HistoryBound::Before(sequence) => (Some(sequence), None),
        HistoryBound::After(sequence) => (None, Some(sequence)),
    };
    Operation::Channels {
        request: ChannelRequest::History {
            channel_id: channel_id.clone(),
            before,
            after,
            limit,
            supports_file_attachments: true,
        },
    }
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
    let prepared = prepare_channel_session(config, pin, session)?;
    let (_, payload) = timeout(
        deadline,
        exchange(config, identity, prepared, None, async |client, _| {
            client.request(operation, MAX_METADATA).await
        }),
    )
    .await
    .context("foreground SSH channel read deadline expired")??;
    channel_payload(payload)
}

fn prepare_channel_session<'a>(
    config: &Config,
    pin: &HostPin,
    session: &'a SessionInfo,
) -> Result<PreparedNative<'a>> {
    prepare(
        config,
        pin,
        session.name.clone(),
        Some(SessionFence {
            session_id: &session.session_id,
            daemon_id: &session.daemon_id,
            session_instance_id: Some(&session.session_instance_id),
        }),
    )
}

fn channel_payload(payload: Payload) -> Result<ChannelResponse> {
    match payload {
        Payload::Channels(response) => Ok(response),
        _ => bail!("native channel read returned a non-channel payload"),
    }
}

async fn observe_channel(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    updates: &mpsc::Sender<ChannelUpdate>,
) -> Result<()> {
    let Ok(delivery) = updates.reserve().await else {
        return Ok(());
    };
    let page = watch_history(client, channel_id, HistoryBound::Latest, MAX_PAGE_LIMIT).await?;
    let mut through = last_post(&page);
    let mut cursor = page.cursor.clone();
    let mut more = false;
    delivery.send(ChannelUpdate::Snapshot(page));

    loop {
        let Ok(delivery) = updates.reserve().await else {
            return Ok(());
        };
        let previous = cursor.sequence;
        let response = watch_request(
            client,
            Operation::Channels {
                request: ChannelRequest::Subscribe {
                    channel_id: channel_id.clone(),
                    after: Some(cursor),
                    limit: MAX_PAGE_LIMIT,
                    wait_ms: if more { 0 } else { MAX_WAIT_MS },
                },
            },
        )
        .await?;
        let batch = project_changes(response, channel_id, previous)?;
        cursor = batch.cursor;
        more = batch.more;
        if batch.posts == 0 {
            if batch.closed {
                delivery.send(ChannelUpdate::Closed);
                return Ok(());
            }
            continue;
        }

        let mut remaining = batch.posts;
        let mut delivery = delivery;
        // A post contributes one public change. This bounds catch-up by this batch
        // even while more posts arrive, and reserves queue capacity before each read.
        loop {
            let page =
                watch_history(client, channel_id, HistoryBound::After(through), remaining).await?;
            ensure!(
                page.cursor.sequence >= cursor.sequence,
                "native history predates the observed channel changes"
            );
            let count = page.messages.len() as u16;
            if !covers_posts(&page, through, remaining) {
                let page =
                    watch_history(client, channel_id, HistoryBound::Latest, MAX_PAGE_LIMIT).await?;
                ensure!(
                    page.cursor.sequence >= cursor.sequence,
                    "native replacement history predates the observed channel changes"
                );
                through = last_post(&page);
                cursor = page.cursor.clone();
                more = false;
                delivery.send(ChannelUpdate::Snapshot(page));
                break;
            }
            through = last_post(&page);
            remaining -= count;
            if page.next_after.is_none() {
                // This history snapshot covers every post through its own cursor,
                // including commits after the subscription reply.
                cursor = page.cursor.clone();
                more = false;
            }
            delivery.send(ChannelUpdate::Appended(page));
            if remaining == 0 {
                break;
            }
            let Ok(next) = updates.reserve().await else {
                return Ok(());
            };
            delivery = next;
        }
        if batch.closed {
            if let Ok(delivery) = updates.reserve().await {
                delivery.send(ChannelUpdate::Closed);
            }
            return Ok(());
        }
    }
}

async fn watch_request(
    client: &mut NativeClient<'_>,
    operation: Operation,
) -> Result<ChannelResponse> {
    let payload = timeout(
        CHANNEL_WATCH_IO_TIMEOUT,
        client.request(&operation, MAX_METADATA),
    )
    .await
    .context("foreground SSH channel watch request deadline expired")??;
    channel_payload(payload)
}

async fn watch_history(
    client: &mut NativeClient<'_>,
    channel_id: &ChannelId,
    bound: HistoryBound,
    limit: u16,
) -> Result<HistoryPage> {
    let response = watch_request(client, history_operation(channel_id, bound, limit)).await?;
    let page = project_history(response, channel_id, bound)?;
    ensure!(
        page.messages.len() <= usize::from(limit),
        "native history exceeded the requested page size"
    );
    ensure!(
        !matches!(bound, HistoryBound::Latest) || page.next_after.is_none(),
        "native latest history did not reach the newest retained post"
    );
    Ok(page)
}

fn last_post(page: &HistoryPage) -> u64 {
    page.messages.last().map_or(0, |post| post.sequence)
}

fn covers_posts(page: &HistoryPage, through: u64, remaining: u16) -> bool {
    let count = page.messages.len() as u16;
    // History projection already checked strict ascending order and the lower
    // bound. Equality here additionally rules out holes anywhere in the page.
    count != 0
        && last_post(page) - through == u64::from(count)
        && (count == remaining || page.next_after.is_some())
}

struct ChangeBatch {
    cursor: ChannelCursor,
    posts: u16,
    more: bool,
    closed: bool,
}

fn project_changes(
    response: ChannelResponse,
    channel_id: &ChannelId,
    mut previous: u64,
) -> Result<ChangeBatch> {
    let ChannelResponse::Changes {
        cursor,
        changes,
        more,
        status,
    } = response
    else {
        bail!("native subscription returned an unexpected response");
    };
    ensure!(
        &cursor.channel_id == channel_id && cursor.sequence >= previous,
        "native subscription returned a foreign or backward cursor"
    );
    let closed = status == ChannelSubscriptionStatus::Closed;
    ensure!(
        changes.len() <= usize::from(MAX_PAGE_LIMIT)
            && (!more || (!closed && changes.len() == usize::from(MAX_PAGE_LIMIT))),
        "native subscription returned an invalid continuation"
    );
    let mut posts = 0;
    for change in changes {
        ensure!(
            change.sequence > previous && change.sequence <= cursor.sequence,
            "native subscription returned changes outside the cursor bounds"
        );
        if change.kind == ChannelChangeKind::Post {
            posts += 1;
        }
        previous = change.sequence;
    }
    ensure!(
        !more || cursor.sequence == previous,
        "native subscription cursor skipped changes beyond its page"
    );
    Ok(ChangeBatch {
        cursor,
        posts,
        more,
        closed,
    })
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
        ChannelChange, ChannelMessage, ChannelSummary, MembershipMode, MessageId, MessageSummary,
        Participant, ParticipantId, ParticipantKind,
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

    fn changes(
        channel: &str,
        sequence: u64,
        changes: &[(u64, ChannelChangeKind)],
        more: bool,
        status: ChannelSubscriptionStatus,
    ) -> ChannelResponse {
        ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: ChannelId(channel.into()),
                sequence,
            },
            changes: changes
                .iter()
                .map(|&(sequence, kind)| ChannelChange { sequence, kind })
                .collect(),
            more,
            status,
        }
    }

    #[test]
    fn subscriptions_accept_filtered_positions_and_final_posts() {
        use ChannelChangeKind::{Post, Settings};
        use ChannelSubscriptionStatus::{Active, Closed};

        let channel = ChannelId("selected".into());
        let idle =
            project_changes(changes("selected", 12, &[], false, Active), &channel, 10).unwrap();
        assert_eq!(
            (idle.cursor.sequence, idle.posts, idle.closed),
            (12, 0, false)
        );
        let final_page = project_changes(
            changes("selected", 21, &[(15, Settings), (19, Post)], false, Closed),
            &channel,
            12,
        )
        .unwrap();
        assert_eq!(
            (
                final_page.cursor.sequence,
                final_page.posts,
                final_page.closed
            ),
            (21, 1, true)
        );
    }

    #[test]
    fn subscriptions_reject_foreign_rewound_and_inconsistent_pages() {
        use ChannelChangeKind::Post;
        use ChannelSubscriptionStatus::Active;

        let channel = ChannelId("selected".into());
        for response in [
            changes("other", 12, &[], false, Active),
            changes("selected", 9, &[], false, Active),
            changes("selected", 12, &[(10, Post)], false, Active),
            changes("selected", 12, &[(13, Post)], false, Active),
            changes("selected", 12, &[(12, Post), (11, Post)], false, Active),
            changes("selected", 12, &[(11, Post)], true, Active),
        ] {
            assert!(project_changes(response, &channel, 10).is_err());
        }
    }

    #[test]
    fn catch_up_requires_contiguous_post_coverage_or_another_page() {
        let channel = ChannelId("selected".into());
        for (sequences, next_after, remaining, can_append) in [
            (&[4, 5][..], None, 2, true),
            (&[4, 5][..], Some(5), 3, true),
            (&[4, 5][..], None, 3, false),
            (&[5, 6][..], None, 2, false),
            (&[4, 6][..], Some(6), 2, false),
            (&[][..], None, 1, false),
        ] {
            let page = project_history(
                history("selected", sequences, None, next_after),
                &channel,
                HistoryBound::After(3),
            )
            .unwrap();
            assert_eq!(covers_posts(&page, 3, remaining), can_append);
        }
    }
}
