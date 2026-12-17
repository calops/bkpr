//! Bounded, sanitized mobile push content derived from a notification record.
use super::MAX_PUSH_PAYLOAD_BYTES;
use super::{NotificationContent, NotificationContentPolicy};
use anyhow::{Result, ensure};
use bkpr_protocol::{Notification, NotificationSource};
use serde::Serialize;
const MAX_SESSION_NAME_BYTES: usize = 1024;
const MAX_DISPLAY_NAME_BYTES: usize = 160;
const MAX_MESSAGE_TEXT_BYTES: usize = 1024;
const ELLIPSIS: &str = "…";

#[derive(Serialize)]
struct PushPayload<'a> {
    #[serde(rename = "type")]
    wire_type: &'static str,
    notification_id: &'a str,
    store_id: &'a str,
    session_id: &'a str,
    session_name: String,
    kind: bkpr_protocol::NotificationKind,
    attention_kind: Option<&'a str>,
    destination: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_text: Option<String>,
}

/// Build one bounded notification push payload.
///
/// Only authenticated source identities and explicitly supplied presentation
/// content enter the payload. Dedicated attachment fields, attachment bytes,
/// terminal contents, prompts, tokens and arbitrary status text are never
/// accepted by this builder; committed message text and display labels can
/// themselves contain sensitive text chosen by the author or user.
pub(super) fn notification_payload(
    notification: &Notification,
    content: &NotificationContent,
    policy: NotificationContentPolicy,
    store_id: &str,
) -> Result<Vec<u8>> {
    let (destination, workspace_id, channel_id, message_id, message_sequence) =
        match &notification.source {
            NotificationSource::Channel(source) => (
                "chat",
                Some(source.workspace_id.as_str()),
                Some(source.channel_id.as_ref()),
                Some(source.message_id.as_ref()),
                Some(source.sequence),
            ),
            NotificationSource::Pane(source) => (
                "workspace",
                source.workspace_id.as_deref(),
                None,
                None,
                None,
            ),
            NotificationSource::Session(_) => ("workspace", None, None, None, None),
        };
    let session_name = sanitize(&notification.source.session().name, MAX_SESSION_NAME_BYTES)
        .unwrap_or_else(|| "Bkpr".into());
    let workspace_name = content
        .workspace_name
        .as_deref()
        .and_then(|value| sanitize(value, MAX_DISPLAY_NAME_BYTES));
    let window_name = content
        .window_name
        .as_deref()
        .and_then(|value| sanitize(value, MAX_DISPLAY_NAME_BYTES));
    let agent_name = content
        .agent_name
        .as_deref()
        .and_then(|value| sanitize(value, MAX_DISPLAY_NAME_BYTES));
    let channel_name = content
        .channel_name
        .as_deref()
        .and_then(|value| sanitize(value, MAX_DISPLAY_NAME_BYTES));
    let message_text = policy
        .include_channel_message_text
        .then_some(content.message_text.as_deref())
        .flatten()
        .filter(|_| matches!(notification.source, NotificationSource::Channel(_)))
        .and_then(|value| sanitize(value, MAX_MESSAGE_TEXT_BYTES));

    // Field order matches the shrink priority below: the chat body yields first,
    // then optional labels, and the session name is the last display field kept.
    let originals = [
        Some(session_name),
        workspace_name,
        window_name,
        agent_name,
        channel_name,
        message_text,
    ];
    let mut caps = [0usize; 6];
    for (cap, value) in caps.iter_mut().zip(&originals) {
        *cap = value.as_ref().map_or(0, String::len);
    }
    let shrink_order = [5usize, 1, 2, 3, 4, 0];
    loop {
        let payload = encode(
            notification,
            store_id,
            destination,
            workspace_id,
            channel_id,
            message_id,
            message_sequence,
            &originals,
            &caps,
        )?;
        if payload.len() <= MAX_PUSH_PAYLOAD_BYTES {
            return Ok(payload);
        }
        let mut progress = false;
        for &index in &shrink_order {
            if originals[index].is_none() || caps[index] == 0 {
                continue;
            }
            let next = if index == 0 {
                if caps[index] <= 4 {
                    0
                } else {
                    (caps[index] / 2).max(4)
                }
            } else if caps[index] <= 8 {
                0
            } else {
                caps[index] / 2
            };
            if next != caps[index] {
                caps[index] = next;
                progress = true;
                break;
            }
        }
        ensure!(progress, "push payload exceeds encrypted transport bound");
    }
}

#[allow(clippy::too_many_arguments)]
fn encode(
    notification: &Notification,
    store_id: &str,
    destination: &'static str,
    workspace_id: Option<&str>,
    channel_id: Option<&str>,
    message_id: Option<&str>,
    message_sequence: Option<u64>,
    originals: &[Option<String>; 6],
    caps: &[usize; 6],
) -> Result<Vec<u8>> {
    let capped = |index: usize| -> Option<String> {
        let source = originals[index].as_deref()?;
        if source.len() <= caps[index] {
            Some(source.to_owned())
        } else {
            truncate_with_ellipsis(source, caps[index])
        }
    };
    let session_name = capped(0).unwrap_or_else(|| ELLIPSIS.to_owned());
    let payload = PushPayload {
        wire_type: "notification",
        notification_id: &notification.id,
        store_id,
        session_id: &notification.source.session().session_id,
        session_name,
        kind: notification.kind,
        attention_kind: notification.attention_kind.as_deref(),
        destination,
        workspace_id,
        workspace_name: capped(1),
        window_name: capped(2),
        agent_name: capped(3),
        channel_name: capped(4),
        channel_id,
        message_id,
        message_sequence,
        message_text: capped(5),
    };
    Ok(serde_json::to_vec(&payload)?)
}

/// Remove control/format characters, normalize whitespace and bound UTF-8 bytes.
fn sanitize(raw: &str, max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let mut out = String::new();
    let mut pending_space = false;
    let mut truncated = false;
    for ch in raw.chars() {
        if ch.is_whitespace() || matches!(ch, '\u{2028}' | '\u{2029}') {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() || is_format(ch) {
            continue;
        }
        let needed = ch.len_utf8() + usize::from(pending_space);
        if out.len().saturating_add(needed) > max_bytes {
            truncated = true;
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    if truncated {
        if max_bytes < ELLIPSIS.len() {
            return None;
        }
        let limit = max_bytes - ELLIPSIS.len();
        out.truncate(out.floor_char_boundary(limit));
        while out.ends_with(char::is_whitespace) {
            out.pop();
        }
        out.push_str(ELLIPSIS);
    }
    let out = out.trim_end().to_owned();
    (!out.is_empty()).then_some(out)
}

fn truncate_with_ellipsis(value: &str, max_bytes: usize) -> Option<String> {
    if value.len() <= max_bytes {
        return Some(value.to_owned());
    }
    if max_bytes < ELLIPSIS.len() {
        return None;
    }
    let mut out = value[..value.floor_char_boundary(max_bytes - ELLIPSIS.len())].to_owned();
    out.truncate(out.floor_char_boundary(out.len()));
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push_str(ELLIPSIS);
    (!out.is_empty()).then_some(out)
}

fn is_format(ch: char) -> bool {
    // Unicode General_Category=Cf: format controls, soft hyphen, bidi/isolate
    // controls, prepended marks and deprecated/tag format ranges.
    matches!(
        ch,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        ChannelAttentionKind, ChannelNotificationSource, NotificationKind, NotificationSource,
        SessionInfo,
        channels::{ChannelId, MessageId},
    };

    fn notification(source: NotificationSource) -> Notification {
        Notification {
            sequence: 1,
            id: "notification-id".into(),
            source,
            kind: NotificationKind::Attention,
            attention_kind: None,
            observed_at_ms: 1,
            expires_at_ms: 2,
        }
    }

    fn session(name: &str) -> SessionInfo {
        SessionInfo {
            name: name.into(),
            session_id: "session-id".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        }
    }

    #[test]
    fn chat_payload_includes_text_and_labels_and_never_attachment_fields() {
        let source = NotificationSource::Channel(ChannelNotificationSource {
            session: session("Main"),
            workspace_id: "workspace-id".into(),
            channel_id: ChannelId("channel-id".into()),
            message_id: MessageId("message-id".into()),
            sequence: 7,
            intent: ChannelAttentionKind::Question,
        });
        let content = NotificationContent {
            workspace_name: Some("Workspace".into()),
            window_name: None,
            agent_name: Some("Agent".into()),
            channel_name: Some("#desk".into()),
            message_text: Some("Please review [File 1]".into()),
        };
        let bytes = notification_payload(
            &notification(source),
            &content,
            NotificationContentPolicy::default(),
            "store-id",
        )
        .unwrap();
        assert!(bytes.len() <= MAX_PUSH_PAYLOAD_BYTES);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["type"], "notification");
        assert_eq!(value["destination"], "chat");
        assert_eq!(value["workspace_id"], "workspace-id");
        assert_eq!(value["workspace_name"], "Workspace");
        assert_eq!(value["agent_name"], "Agent");
        assert_eq!(value["channel_name"], "#desk");
        assert_eq!(value["channel_id"], "channel-id");
        assert_eq!(value["message_id"], "message-id");
        assert_eq!(value["message_sequence"], 7);
        assert_eq!(value["message_text"], "Please review [File 1]");
        assert!(value.get("attachments").is_none());
        assert!(value.get("attachment").is_none());
    }

    #[test]
    fn content_policy_can_disable_chat_text_without_removing_labels() {
        let source = NotificationSource::Channel(ChannelNotificationSource {
            session: session("Main"),
            workspace_id: "workspace-id".into(),
            channel_id: ChannelId("channel-id".into()),
            message_id: MessageId("message-id".into()),
            sequence: 7,
            intent: ChannelAttentionKind::Report,
        });
        let content = NotificationContent {
            workspace_name: Some("Workspace".into()),
            agent_name: Some("Agent".into()),
            channel_name: Some("#desk".into()),
            message_text: Some("private body".into()),
            ..Default::default()
        };
        let bytes = notification_payload(
            &notification(source),
            &content,
            NotificationContentPolicy {
                include_channel_message_text: false,
            },
            "store-id",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("message_text").is_none());
        assert_eq!(value["agent_name"], "Agent");
        assert_eq!(value["workspace_name"], "Workspace");
        assert_eq!(value["destination"], "chat");
    }

    #[test]
    fn sanitizes_control_and_format_characters_and_truncates_utf8_with_ellipsis() {
        let source = NotificationSource::Pane(bkpr_protocol::PaneNotificationSource {
            session: session("Main"),
            workspace_id: Some("workspace-id".into()),
            window_id: None,
            pane_id: "pane-id".into(),
            harness: bkpr_protocol::HarnessKind::Omp,
            process: bkpr_protocol::ProcessIdentity {
                pid: 1,
                birth: "birth".into(),
            },
            launch_id: None,
            binding_generation: None,
        });
        let raw_message = format!(
            "\u{1b}[31mhello\u{202e}\u{00ad}\u{0600}\nworld\u{200b} {}",
            "界".repeat(400)
        );
        let content = NotificationContent {
            workspace_name: Some("  Work\n\tspace\u{7}".into()),
            window_name: None,
            agent_name: Some("Ag\u{1b}ent".into()),
            channel_name: None,
            message_text: Some(raw_message),
        };
        // Pane notifications never carry chat text even if a caller supplies it.
        let bytes = notification_payload(
            &notification(source.clone()),
            &content,
            NotificationContentPolicy::default(),
            "store-id",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["destination"], "workspace");
        assert_eq!(value["workspace_name"], "Work space");
        assert_eq!(value["agent_name"], "Agent");
        assert!(value.get("message_text").is_none());
        assert_eq!(value["session_name"], "Main");

        let channel = NotificationSource::Channel(ChannelNotificationSource {
            session: session("Main"),
            workspace_id: "workspace-id".into(),
            channel_id: ChannelId("channel-id".into()),
            message_id: MessageId("message-id".into()),
            sequence: 1,
            intent: ChannelAttentionKind::Question,
        });
        let bytes = notification_payload(
            &notification(channel),
            &content,
            NotificationContentPolicy::default(),
            "store-id",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let message = value["message_text"].as_str().unwrap();
        assert!(!message.chars().any(char::is_control));
        assert!(!message.contains('\u{202e}') && !message.contains('\u{200b}'));
        assert!(!message.contains('\u{00ad}') && !message.contains('\u{0600}'));
        assert!(message.ends_with('…'));
        assert!(message.len() <= MAX_MESSAGE_TEXT_BYTES);
        assert!(bytes.len() <= MAX_PUSH_PAYLOAD_BYTES);
    }

    #[test]
    fn worst_case_identities_and_labels_stay_within_bound() {
        let source = NotificationSource::Channel(ChannelNotificationSource {
            session: session(&"é".repeat(1024)),
            workspace_id: "\"".repeat(256),
            channel_id: ChannelId("\\".repeat(256)),
            message_id: MessageId("\"".repeat(256)),
            sequence: u64::MAX,
            intent: ChannelAttentionKind::Report,
        });
        let content = NotificationContent {
            workspace_name: Some("\"".repeat(160)),
            window_name: Some("\\".repeat(160)),
            agent_name: Some("\"".repeat(160)),
            channel_name: Some("\\".repeat(160)),
            message_text: Some("\"".repeat(1024)),
        };
        let bytes = notification_payload(
            &notification(source),
            &content,
            NotificationContentPolicy::default(),
            "store-id",
        )
        .unwrap();
        assert!(bytes.len() <= MAX_PUSH_PAYLOAD_BYTES);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["notification_id"], "notification-id");
        assert_eq!(value["workspace_id"], "\"".repeat(256));
        assert_eq!(value["channel_id"], "\\".repeat(256));
    }
}
