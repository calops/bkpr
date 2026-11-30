use super::{Store, json, new_id, staging_expiry, unix_time_ms};
use crate::channels::{ChannelAuthority, ChannelEngine, artifacts::ArtifactWriter};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{
    AttachmentDescriptor, AttachmentFile, AttachmentFileSpec, AttachmentId, AttachmentMediaType,
    ChannelId, ChannelMessage, ChannelResponse, MAX_ID_BYTES, ParticipantId,
};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

const GIB: u64 = 1 << 30;
const MAX_ACTIVE: usize = 4;
const MAX_STAGED: u64 = 4 * GIB;
const MAX_RETAINED: u64 = 32 * GIB;
const DISK_RESERVE: u64 = GIB / 4;

/// Verified caller context for one channel file operation. A request's fields are not authority.
pub struct FileAccess<'a> {
    /// Authenticated user identity, or agent launch and exact binding identity. Never a bearer token.
    pub principal: &'a str,
    /// Current agent workspace, or `None` for the session user.
    pub workspace: Option<&'a str>,
    /// Recheck the live caller against the resolved workspace at each admission.
    pub admit: &'a dyn Fn(&str) -> Result<ChannelAuthority>,
    /// True after the requesting connection or session retires.
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Outcome of explicit upload admission with the original scoped key and metadata.
pub enum FileUploadStart {
    /// Exact retry of an already durable publication; do not resend bytes.
    Ready(AttachmentDescriptor),
    /// Fresh reservation. Dropping the writer cancels it without publishing a descriptor.
    Write(FileUpload),
}

/// Observed state of a key under the same session, authenticated principal and channel.
pub enum FileUploadStatus {
    /// No current or retained transfer. Only explicit retry may start again at offset zero.
    Missing,
    /// A live stream owns this reservation; this is not evidence of finalization.
    Active,
    /// Durable finalization; posting remains a separate mutation.
    Ready(AttachmentDescriptor),
}

struct Reservation {
    id: AttachmentId,
    channel: ChannelId,
    principal: String,
    key: String,
    bytes: u64,
}

#[derive(Default)]
pub(in crate::channels) struct ActiveUploads(Vec<Arc<Reservation>>);
impl ActiveUploads {
    fn contains(&self, channel: &ChannelId, principal: &str, key: &str) -> bool {
        self.0
            .iter()
            .any(|r| &r.channel == channel && r.principal == principal && r.key == key)
    }
}

struct Permit {
    reservation: Arc<Reservation>,
    active: Arc<Mutex<ActiveUploads>>,
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap()
            .0
            .retain(|r| !Arc::ptr_eq(r, &self.reservation));
    }
}

/// Bounded, sequential private file sink; a partial or dropped upload is never readable by ID.
pub struct FileUpload {
    writer: ArtifactWriter,
    permit: Permit,
    actor: ParticipantId,
    spec: AttachmentFileSpec,
    spec_hash: [u8; 32],
}
impl Write for FileUpload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl ChannelEngine {
    /// Open a pinned snapshot after checking current channel read authority. The path never comes from the caller.
    pub fn open_file(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        id: &AttachmentId,
    ) -> Result<(AttachmentDescriptor, std::fs::File)> {
        self.with_role_store(&access.cancelled, |store| {
            let (record, authority) = store.access(channel, &access.admit, access.workspace)?;
            record.require_shared()?;
            let descriptor = store.resolve_file(channel, id, &authority.actor.id)?;
            let file = descriptor
                .file
                .as_ref()
                .context("file metadata unavailable")?;
            let reader = store
                .artifacts
                .open_reader(id.as_ref(), &file.display_name)?;
            ensure!(
                reader.metadata()?.len() == u64::from(descriptor.byte_len),
                "snapshot length changed"
            );
            Ok((descriptor, reader))
        })
    }

    /// Reserve bounded staging under the authenticated caller. Opens no caller-supplied path.
    pub fn begin_file(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
        spec: AttachmentFileSpec,
    ) -> Result<FileUploadStart> {
        spec.validate()?;
        valid_scope(access, key)?;
        let spec_hash: [u8; 32] = Sha256::digest(serde_json::to_vec(&spec)?).into();
        self.with_role_store(&access.cancelled, |store| {
            let actor = store.file_sender(access, channel)?;
            if let Some((descriptor, hash)) = store.finalized(access, channel, key)? {
                ensure!(
                    hash == spec_hash,
                    "transfer key conflicts with finalized metadata"
                );
                return Ok(FileUploadStart::Ready(descriptor));
            }
            store.reclaim_files()?;
            let (count, pending) = {
                let active = self.uploads.lock().unwrap();
                ensure!(
                    !active.contains(channel, access.principal, key),
                    "transfer already active"
                );
                ensure!(
                    active.0.len() < MAX_ACTIVE,
                    "file transfer concurrency exhausted"
                );
                (
                    active.0.len() as u64,
                    active.0.iter().map(|r| r.bytes).sum::<u64>(),
                )
            };
            store.check_capacity(pending + spec.byte_len, count + 1, true)?;
            ensure!(
                fs2::available_space(&self.root)? >= DISK_RESERVE + pending + spec.byte_len,
                "insufficient free disk for attachment"
            );
            let id = AttachmentId(new_id());
            let writer = store
                .artifacts
                .start(id.as_ref(), spec.byte_len, &spec.display_name)?;
            let reservation = Arc::new(Reservation {
                id,
                channel: channel.clone(),
                principal: access.principal.to_owned(),
                key: key.to_owned(),
                bytes: spec.byte_len,
            });
            self.uploads.lock().unwrap().0.push(reservation.clone());
            Ok(FileUploadStart::Write(FileUpload {
                writer,
                permit: Permit {
                    reservation,
                    active: self.uploads.clone(),
                },
                actor,
                spec,
                spec_hash,
            }))
        })
    }

    /// Recheck authority and observe the scoped transfer without starting or replaying it.
    pub fn file_status(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
    ) -> Result<FileUploadStatus> {
        valid_scope(access, key)?;
        self.with_role_store(&access.cancelled, |store| {
            store.file_sender(access, channel)?;
            if let Some((descriptor, _)) = store.finalized(access, channel, key)? {
                return Ok(FileUploadStatus::Ready(descriptor));
            }
            Ok(
                if self
                    .uploads
                    .lock()
                    .unwrap()
                    .contains(channel, access.principal, key)
                {
                    FileUploadStatus::Active
                } else {
                    FileUploadStatus::Missing
                },
            )
        })
    }

    /// Verify the length and digest, sync the snapshot, recheck membership, and commit its descriptor.
    /// A lost success reply can be recovered with [`Self::file_status`].
    pub fn finish_file(
        &self,
        access: &FileAccess<'_>,
        upload: FileUpload,
        expected_sha256: &str,
    ) -> Result<AttachmentDescriptor> {
        let FileUpload {
            writer,
            permit,
            actor,
            spec,
            spec_hash,
        } = upload;
        let r = &permit.reservation;
        ensure!(
            Arc::ptr_eq(&self.uploads, &permit.active)
                && access.principal == r.principal
                && !(access.cancelled)(),
            "transfer authority expired"
        );
        let published = writer.finish(expected_sha256)?;
        self.with_role_store(&access.cancelled, |store| {
            ensure!(store.file_sender(access,&r.channel)? == actor, "transfer sender changed");
            store.check_capacity(r.bytes, 1, true)?;
            let download_only = spec.download_only || published.download_only(&spec.display_name, &spec.mime_type);
            let file = AttachmentFile{session_id:store.session_id.clone(),host_path:published.path().to_owned(),display_name:spec.display_name,mime_type:spec.mime_type,sha256:expected_sha256.to_owned(),download_only};
            file.validate()?;
            let attachment = AttachmentDescriptor{id:r.id.clone(),byte_len:spec.byte_len.try_into()?,media_type:AttachmentMediaType::File,alt_text:spec.alt_text,file:Some(file)};
            let tx = store.connection.transaction()?;
            tx.execute("INSERT INTO channel_files(id,channel_id,descriptor,byte_len,principal,actor,transfer_key,spec_hash,expires_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![r.id.as_ref(),r.channel.as_ref(),serde_json::to_string(&attachment)?,r.bytes,r.principal,actor.as_ref(),r.key,spec_hash,staging_expiry(unix_time_ms()?)?])?;
            tx.commit()?;
            published.retain();
            Ok(attachment)
        })
    }
}

fn valid_scope(access: &FileAccess<'_>, key: &str) -> Result<()> {
    for value in [access.principal, key] {
        ensure!(
            !value.is_empty()
                && value.len() <= MAX_ID_BYTES
                && !value.chars().any(char::is_control),
            "invalid transfer principal or key"
        );
    }
    Ok(())
}

impl Store {
    fn file_sender(&self, access: &FileAccess<'_>, channel: &ChannelId) -> Result<ParticipantId> {
        let (record, authority) = self.access(channel, &access.admit, access.workspace)?;
        record.require_shared()?;
        self.require_compose(channel, &record, &authority)?;
        Ok(authority.actor.id)
    }

    fn finalized(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
    ) -> Result<Option<(AttachmentDescriptor, [u8; 32])>> {
        Ok(self.connection.query_row("SELECT descriptor,spec_hash FROM channel_files WHERE channel_id=?1 AND principal=?2 AND transfer_key=?3 AND (expires_ms IS NULL OR expires_ms>?4)",params![channel.as_ref(),access.principal,key,unix_time_ms()?], |row| Ok((json(row,0)?,row.get(1)?))).optional()?)
    }

    pub(super) fn check_capacity(&self, bytes: u64, files: u64, staging: bool) -> Result<()> {
        let (total,count,staged,unposted):(u64,u64,u64,u64) = self.connection.query_row("SELECT total_bytes,total_files,staged_bytes,staged_files FROM channel_file_budget WHERE singleton=1",[],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        ensure!(
            total.saturating_add(bytes) <= MAX_RETAINED && count.saturating_add(files) <= 65536,
            "retained attachment capacity exhausted"
        );
        ensure!(
            !staging
                || (staged.saturating_add(bytes) <= MAX_STAGED
                    && unposted.saturating_add(files) <= 4096),
            "staged attachment capacity exhausted"
        );
        Ok(())
    }

    pub(super) fn reclaim_files(&mut self) -> Result<()> {
        self.connection.execute("DELETE FROM channel_files WHERE id IN (SELECT id FROM channel_files WHERE expires_ms<=?1 ORDER BY expires_ms,id LIMIT 128)",[unix_time_ms()?])?;
        let mut query = self
            .connection
            .prepare("SELECT id,display_name FROM channel_file_unlinks LIMIT 128")?;
        let garbage = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        if !garbage.is_empty() {
            let tx = self.connection.transaction()?;
            for (id, name) in garbage {
                self.artifacts.remove(&id, &name)?;
                tx.execute("DELETE FROM channel_file_unlinks WHERE id=?1", [id])?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    pub(super) fn resolve_file(
        &mut self,
        channel: &ChannelId,
        id: &AttachmentId,
        actor: &ParticipantId,
    ) -> Result<AttachmentDescriptor> {
        let now = unix_time_ms()?;
        let stored:Option<AttachmentDescriptor>=self.connection.query_row("SELECT f.descriptor FROM channel_files f LEFT JOIN staged_attachments s ON f.legacy_id=s.id WHERE f.channel_id=?1 AND f.id=?2 AND (s.expires_ms IS NULL OR s.expires_ms>?3) AND (f.expires_ms IS NULL OR (f.expires_ms>?3 AND f.actor=?4))",params![channel.as_ref(),id.as_ref(),now,actor.as_ref()],|r|json(r,0)).optional()?;
        if let Some(attachment) = stored {
            let file = attachment
                .file
                .as_ref()
                .context("missing attachment file metadata")?;
            ensure!(
                file.session_id == self.session_id
                    && file.host_path == self.artifacts.path(id.as_ref(), &file.display_name)?,
                "attachment snapshot identity changed"
            );
            return Ok(attachment);
        }
        let ChannelResponse::Attachment {
            mut attachment,
            bytes,
        } = self.attachment(channel, id)?
        else {
            unreachable!()
        };
        self.check_capacity(bytes.len() as u64, 1, false)?;
        let display_name = format!("{}.png", id.as_ref());
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let mut writer = self
            .artifacts
            .start(id.as_ref(), bytes.len() as u64, &display_name)?;
        writer.write_all(&bytes)?;
        let published = writer.finish(&sha256)?;
        attachment.file = Some(AttachmentFile {
            display_name,
            mime_type: "image/png".into(),
            session_id: self.session_id.clone(),
            host_path: published.path().to_owned(),
            sha256,
            download_only: false,
        });
        let tx = self.connection.transaction()?;
        tx.execute("INSERT INTO channel_files(id,channel_id,descriptor,byte_len,legacy_id) VALUES(?1,?2,?3,?4,?1)",params![id.as_ref(),channel.as_ref(),serde_json::to_string(&attachment)?,attachment.byte_len])?;
        tx.commit()?;
        published.retain();
        Ok(attachment)
    }
}

pub(super) fn promote_file(
    tx: &Transaction<'_>,
    channel: &ChannelId,
    id: &AttachmentId,
    actor: &ParticipantId,
    now: u64,
) -> Result<bool> {
    let state:Option<(Option<u64>,String)>=tx.query_row("SELECT expires_ms,actor FROM channel_files WHERE id=?1 AND channel_id=?2 AND legacy_id IS NULL",params![id.as_ref(),channel.as_ref()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((expiry, owner)) = state else {
        return Ok(false);
    };
    if let Some(expiry) = expiry {
        ensure!(
            expiry > now && actor.as_ref() == owner,
            "channel attachment unavailable"
        );
        tx.execute(
            "UPDATE channel_files SET expires_ms=NULL WHERE id=?1",
            [id.as_ref()],
        )?;
    }
    Ok(true)
}

pub(super) fn compatible_read(
    response: ChannelResponse,
    supports_files: bool,
) -> Result<ChannelResponse> {
    if !supports_files {
        let legacy = |message: &ChannelMessage| {
            message
                .attachments
                .iter()
                .all(|a| a.media_type == AttachmentMediaType::Png)
        };
        let supported = match &response {
            ChannelResponse::Message { message } => legacy(message),
            ChannelResponse::History { messages, .. } => messages.iter().all(legacy),
            _ => unreachable!(),
        };
        ensure!(
            supported,
            "channel contains file attachments; upgrade this client to read them"
        );
    }
    Ok(response)
}
