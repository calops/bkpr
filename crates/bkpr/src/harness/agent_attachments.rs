use anyhow::{Context, Result, ensure};
use bkpr_client::channel_files::{Source, TransferClient, UploadMetadata, mime_from_name};
use bkpr_protocol::channels::{AttachmentId, ChannelId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_PATH_BYTES: usize = 4096;

/// Translate a launch-local path operation into a typed channel transfer.
#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::harness) enum AttachmentToolRequest {
    ChannelUpload {
        channel_id: ChannelId,
        path: Option<PathBuf>,
        transfer_key: Option<String>,
        alt_text: Option<String>,
    },
    ChannelFetch {
        channel_id: ChannelId,
        attachment_id: AttachmentId,
        path: Option<PathBuf>,
    },
}

impl AttachmentToolRequest {
    pub(super) fn dispatch(
        self,
        client: &TransferClient<'_>,
        credential: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        if let Self::ChannelUpload {
            transfer_key: Some(key),
            ..
        } = &self
        {
            ensure!(
                !key.contains(credential),
                "transfer key contains a private capability"
            );
        }
        match self {
            Self::ChannelUpload {
                channel_id,
                path: None,
                transfer_key,
                alt_text,
            } => {
                ensure!(alt_text.is_none(), "status lookup does not accept alt_text");
                let key =
                    transfer_key.context("channel_upload requires a path or a transfer_key")?;
                let attachment = client.status(&channel_id, &key, cancel)?;
                Ok(json!({"kind":"attachment_status","transfer_key":key,"attachment":attachment}))
            }
            Self::ChannelUpload {
                channel_id,
                path: Some(path),
                transfer_key,
                alt_text,
            } => {
                validate_path(&path)?;
                let display_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("attachment source needs a UTF-8 filename")?;
                let mut source =
                    Source::open(&path).context("open the attachment in the calling harness")?;
                let key = transfer_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let attachment = client.upload(
                    &channel_id,
                    &key,
                    &mut source,
                    UploadMetadata {
                        display_name,
                        media_type: mime_from_name(display_name),
                        alt_text: alt_text.as_deref(),
                    },
                    cancel,
                    |_| {},
                ).with_context(|| format!("channel upload (check status with transfer_key {key:?} before retrying)"))?;
                Ok(json!({"kind":"attachment_uploaded","attachment":attachment,"transfer_key":key}))
            }
            Self::ChannelFetch {
                channel_id,
                attachment_id,
                path,
            } => {
                if let Some(destination) = path {
                    validate_path(&destination)?;
                    let attachment = client.download(
                        &channel_id,
                        &attachment_id,
                        &destination,
                        false,
                        cancel,
                    )?;
                    Ok(json!({"kind":"attachment_fetched","attachment":attachment}))
                } else {
                    let attachment = client.resolve(&channel_id, &attachment_id, cancel)?;
                    let file = attachment
                        .file
                        .as_ref()
                        .context("attachment has no local reference")?;
                    let source = Source::open(&file.host_path)
                        .context("attachment is not readable by the calling harness")?;
                    ensure!(
                        source.len() == u64::from(attachment.byte_len),
                        "attachment reference size does not match its descriptor"
                    );
                    Ok(json!({"kind":"attachment_resolved","attachment":attachment}))
                }
            }
        }
    }
}

fn validate_path(path: &Path) -> Result<()> {
    let name = path.to_str().context("attachment path must be UTF-8")?;
    super::super::validate_text(name, MAX_PATH_BYTES, "attachment path")?;
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "attachment path must name an absolute local file"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        Payload,
        channels::{
            AttachmentDescriptor, AttachmentFile, AttachmentMediaType, ChannelRequest,
            ChannelResponse,
        },
    };
    use std::{cell::Cell, os::unix::net::UnixStream};

    #[test]
    fn authorized_snapshot_outside_the_callers_filesystem_is_not_returned_or_fetched() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let resolved = Cell::new(false);
        let connect = |request| {
            let ChannelRequest::ResolveAttachment { attachment_id, .. } = request else {
                panic!("an inaccessible local path must not trigger a content request")
            };
            assert!(!resolved.replace(true), "must not replay the resolution");
            let (socket, _) = UnixStream::pair()?;
            Ok((
                socket,
                Payload::Channels(ChannelResponse::AttachmentResolved {
                    attachment: AttachmentDescriptor {
                        id: attachment_id,
                        media_type: AttachmentMediaType::File,
                        byte_len: 1,
                        alt_text: None,
                        file: Some(AttachmentFile {
                            session_id: "session".into(),
                            host_path: directory.path().join("not-mounted.txt"),
                            display_name: "not-mounted.txt".into(),
                            mime_type: "text/plain".into(),
                            sha256: "0".repeat(64),
                            download_only: false,
                        }),
                    },
                }),
            ))
        };
        let request = AttachmentToolRequest::ChannelFetch {
            channel_id: ChannelId("channel".into()),
            attachment_id: AttachmentId("attachment".into()),
            path: None,
        };
        let error = request
            .dispatch(
                &TransferClient::Relay { connect: &connect },
                "fixture-token",
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert!(resolved.get());
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
