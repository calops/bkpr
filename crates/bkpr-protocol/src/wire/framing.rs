//! Fixed, allocation-free admission header. No negotiation or replay is implicit.
use super::{MAX_NATIVE_DEPTH, g};
use crate::PROTOCOL_VERSION;
use anyhow::{Result, ensure};
use planus::ReadAsRoot;
use std::io::{Read, Write};

/// Native frame header size in bytes.
pub const HEADER_LEN: usize = 24;
/// Bytes added to a native payload by framing.
pub const FRAME_OVERHEAD: usize = HEADER_LEN;
/// Maximum native request payload size in bytes, excluding its header.
pub const MAX_REQUEST: usize = 8 * 1024 * 1024;
/// Maximum native response payload size in bytes, excluding its header.
pub const MAX_RESPONSE: usize = 96 * 1024 * 1024;
/// Maximum client-event payload size in bytes, excluding its header.
pub const MAX_CLIENT_EVENT: usize = MAX_REQUEST;
/// Capability bit requiring binary pane-scene support.
pub const CAP_BINARY_SCENE: u64 = 1;
/// Capability bit requiring typed request-failure support.
pub const CAP_TYPED_FAILURE: u64 = 2;
/// Capability bit requiring connection-bound client-lifetime support.
pub const CAP_CLIENT_LIFETIME: u64 = 4;
/// Baseline required capability bits emitted on native frames and remote handshakes.
pub const SUPPORTED_CAPABILITIES: u64 = CAP_BINARY_SCENE | CAP_TYPED_FAILURE | CAP_CLIENT_LIFETIME;
// Per-request capabilities are not part of the connection's baseline mask.
pub(super) const CAP_CHANNEL_POST_SOURCE: u64 = 8;
/// Per-request requirement for typed workspace role operations.
pub const CAP_WORKSPACE_ROLES: u64 = 16;
pub(super) const CAP_ROLE_DECISION_GENERATION: u64 = 32;
/// Per-request requirement for typed graphical display access.
pub const CAP_DISPLAY_ACCESS: u64 = 256;
pub(super) const CAP_DISPLAY_WHEEL_NOTCH: u64 = 512;
pub(super) const CAP_CHANNEL_REPLY_ACK: u64 = 1024;
pub(super) const CAP_CURATED_USAGE: u64 = 2048;
pub(super) const CAP_CHANNEL_ATTACHMENT_SPANS: u64 = 8192;
pub(super) const CAP_CHANNEL_AGENT_POST_DEFAULTS: u64 = 16384;
pub(super) const CAP_CHANNEL_QUESTIONS: u64 = 32768;

#[cfg(test)]
mod curated_usage_tests {
    use super::*;
    use crate::{Operation, Request, wire::Codec};

    #[test]
    fn only_a_curated_request_requires_the_new_daemon_capability() {
        for curated in [false, true] {
            let request = Request::new(Operation::Usage {
                after: None,
                wait_ms: 0,
                curated,
            });
            let mut codec = Codec::new();
            let payload = codec.encode_request(&request).unwrap();
            let header = header(Kind::Request, payload).unwrap();
            assert!(frame_payload_len(&header, Kind::Request, MAX_REQUEST).is_ok());
            let legacy = frame_payload_len_with_capabilities(
                &header,
                Kind::Request,
                MAX_REQUEST,
                SUPPORTED_CAPABILITIES,
            );
            if curated {
                assert!(
                    legacy
                        .unwrap_err()
                        .to_string()
                        .contains("unsupported required native capabilities")
                );
            } else {
                assert_eq!(legacy.unwrap(), payload.len());
            }
        }
    }
}

/// Native payload category used for header admission and size limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    /// Client-to-daemon operation.
    Request = 1,
    /// Daemon reply to an operation.
    Response = 2,
    /// Daemon event on a registered client's lifetime connection.
    ClientEvent = 3,
}
impl Kind {
    /// Maximum payload bytes accepted for this category, excluding its header.
    pub const fn max_payload(self) -> usize {
        match self {
            Self::Request => MAX_REQUEST,
            Self::Response => MAX_RESPONSE,
            Self::ClientEvent => MAX_CLIENT_EVENT,
        }
    }
}

/// Return the declared length after validating the native header and expected kind.
/// Reject unknown required capabilities and lengths above either `max` or the kind's limit.
pub fn frame_payload_len(header: &[u8], expected: Kind, max: usize) -> Result<usize> {
    let capabilities = if expected == Kind::Request {
        SUPPORTED_CAPABILITIES
            | CAP_CHANNEL_POST_SOURCE
            | CAP_WORKSPACE_ROLES
            | CAP_ROLE_DECISION_GENERATION
            | CAP_DISPLAY_ACCESS
            | CAP_DISPLAY_WHEEL_NOTCH
            | CAP_CHANNEL_REPLY_ACK
            | CAP_CURATED_USAGE
            | CAP_CHANNEL_ATTACHMENT_SPANS
            | CAP_CHANNEL_AGENT_POST_DEFAULTS
            | CAP_CHANNEL_QUESTIONS
    } else {
        SUPPORTED_CAPABILITIES
    };
    frame_payload_len_with_capabilities(header, expected, max, capabilities)
}

pub(super) fn frame_payload_len_with_capabilities(
    header: &[u8],
    expected: Kind,
    max: usize,
    capabilities: u64,
) -> Result<usize> {
    ensure!(header.len() == HEADER_LEN, "incomplete native frame header");
    ensure!(
        &header[..4] == b"BKPR",
        "not a Bkpr native frame (old JSON transport is unsupported)"
    );
    let version = u32::from_le_bytes(header[4..8].try_into()?);
    ensure!(
        version == PROTOCOL_VERSION,
        "unsupported Bkpr wire family {version}; expected {PROTOCOL_VERSION}"
    );
    ensure!(
        header[8] == expected as u8,
        "unexpected or unsupported native message kind {}",
        header[8]
    );
    ensure!(
        header[9..12] == [0; 3],
        "nonzero native frame reserved bits"
    );
    let unsupported = u64::from_le_bytes(header[16..24].try_into()?) & !capabilities;
    ensure!(
        unsupported == 0,
        "unsupported required native capabilities {unsupported:#x}"
    );
    let length = u32::from_le_bytes(header[12..16].try_into()?) as usize;
    ensure!(
        length <= max.min(expected.max_payload()),
        "native frame exceeds payload limit"
    );
    Ok(length)
}

fn header(kind: Kind, payload: &[u8]) -> Result<[u8; HEADER_LEN]> {
    let length = payload.len();
    ensure!(
        length <= kind.max_payload(),
        "native frame exceeds payload limit"
    );
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(b"BKPR");
    header[4..8].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    header[8] = kind as u8;
    header[12..16].copy_from_slice(&u32::try_from(length)?.to_le_bytes());
    let capabilities = SUPPORTED_CAPABILITIES
        | if kind == Kind::Request {
            request_capabilities(payload).unwrap_or(0)
        } else {
            0
        };
    header[16..24].copy_from_slice(&capabilities.to_le_bytes());
    Ok(header)
}

fn request_capabilities(payload: &[u8]) -> planus::Result<u64> {
    let mut operation = g::RequestRef::read_as_root(payload)?.operation()?;
    for _ in 0..=MAX_NATIVE_DEPTH {
        let channel = match operation {
            g::OperationRef::OperationClient(client) => {
                operation = client.request()?;
                continue;
            }
            g::OperationRef::OperationAgent(agent) => match agent.request()? {
                g::AgentRequestRef::AgentRequestChannels(channels) => channels.request()?,
                g::AgentRequestRef::AgentRequestChannelDirectPost(post) => {
                    return Ok(post_capabilities(post.post()?));
                }
                g::AgentRequestRef::AgentRequestControl(control) => {
                    operation = control.request()?;
                    continue;
                }
                g::AgentRequestRef::AgentRequestRoleRequest(_)
                | g::AgentRequestRef::AgentRequestRoleRelease(_)
                | g::AgentRequestRef::AgentRequestRoleStatus(_) => return Ok(CAP_WORKSPACE_ROLES),
                g::AgentRequestRef::AgentRequestDisplay(display) => {
                    return display_capabilities(display.request()?);
                }
                _ => return Ok(0),
            },
            g::OperationRef::OperationUsage(usage) => {
                return Ok(if usage.curated()? {
                    CAP_CURATED_USAGE
                } else {
                    0
                });
            }
            g::OperationRef::OperationChannels(channels) => channels.request()?,
            g::OperationRef::OperationRoles(roles) => {
                let decision = matches!(roles.request()?, g::RoleRequestRef::RoleRequestDecide(_));
                return Ok(CAP_WORKSPACE_ROLES
                    | if decision {
                        CAP_ROLE_DECISION_GENERATION
                    } else {
                        0
                    });
            }
            g::OperationRef::OperationDisplay(display) => return display_capabilities(display),
            _ => return Ok(0),
        };
        return Ok(match channel {
            g::ChannelRequestRef::ChannelRequestPost(post) => post_capabilities(post.post()?),
            g::ChannelRequestRef::ChannelRequestPostUser(post) => post_capabilities(post.post()?),
            g::ChannelRequestRef::ChannelRequestPostUserWithCoordinator(post) => {
                post_capabilities(post.post()?)
            }
            g::ChannelRequestRef::ChannelRequestCreate(create) => {
                settings_capabilities(create.settings()?)
            }
            g::ChannelRequestRef::ChannelRequestSetSettings(update) => {
                settings_capabilities(update.settings()?)
            }
            _ => 0,
        });
    }
    Ok(0)
}

fn display_capabilities(display: g::OperationDisplayRef<'_>) -> planus::Result<u64> {
    let input = match display.action()? {
        g::DisplayActionRef::DisplaySend(send) => Some(send.input()?),
        g::DisplayActionRef::DisplayFocus(focus) => focus.input()?,
        g::DisplayActionRef::DisplayModifiedFocus(focus) => Some(focus.input()?),
        _ => None,
    };
    Ok(CAP_DISPLAY_ACCESS
        | if matches!(input, Some(g::DisplayInputRef::DisplayWheel(_))) {
            CAP_DISPLAY_WHEEL_NOTCH
        } else {
            0
        })
}

fn settings_capabilities(settings: g::ChannelSettingsRef<'_>) -> u64 {
    // Legacy readers would drop these fields and store a different policy.
    if matches!(
        (
            settings.attention_notes(),
            settings.agent_wake_coordinator()
        ),
        (Ok(false), Ok(false))
    ) {
        0
    } else {
        CAP_CHANNEL_AGENT_POST_DEFAULTS
    }
}

fn post_capabilities(post: g::ChannelPostRef<'_>) -> u64 {
    // Legacy readers skip these slots even when they are malformed.
    let source = if matches!(post.source(), Ok(None)) {
        0
    } else {
        CAP_CHANNEL_POST_SOURCE
    };
    let reply_ack = if matches!(post.acknowledge_reply(), Ok(false)) {
        0
    } else {
        CAP_CHANNEL_REPLY_ACK
    };
    let spans = if matches!(post.attachment_spans(), Ok(None)) {
        0
    } else {
        CAP_CHANNEL_ATTACHMENT_SPANS
    };
    let questions = if matches!(post.questions(), Ok(None)) {
        0
    } else {
        CAP_CHANNEL_QUESTIONS
    };
    source | reply_ack | spans | questions
}

/// Read one owned payload after admitting its header; reject truncation or allocation failure.
/// The returned bytes exclude the header and still require payload decoding.
pub fn read_frame(reader: &mut impl Read, expected: Kind, max: usize) -> Result<Vec<u8>> {
    let mut header = [0; HEADER_LEN];
    reader.read_exact(&mut header)?;
    let length = frame_payload_len(&header, expected, max)?;
    let mut payload = Vec::new();
    payload.try_reserve_exact(length)?;
    payload.resize(length, 0);
    reader.read_exact(&mut payload)?;
    Ok(payload)
}
/// Write a native header and payload without flushing or validating the payload's contents.
/// Channel post requests declare the optional semantics they require in the header.
/// An I/O error may follow a partial write and does not establish safe replay.
pub fn write_frame(writer: &mut impl Write, kind: Kind, payload: &[u8]) -> Result<()> {
    writer.write_all(&header(kind, payload)?)?;
    writer.write_all(payload)?;
    Ok(())
}
/// Copy a payload into an owned native frame for queued writes.
/// Enforces the kind's size limit and declares the request's required capabilities in the header.
pub fn encode_frame(kind: Kind, payload: &[u8]) -> Result<Vec<u8>> {
    let header = header(kind, payload)?;
    let mut frame = Vec::new();
    frame.try_reserve_exact(HEADER_LEN + payload.len())?;
    frame.extend_from_slice(&header);
    frame.extend_from_slice(payload);
    Ok(frame)
}
