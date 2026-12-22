use super::{Store, json, new_id, staging_expiry, unix_time_ms};
use crate::channels::{ChannelAuthority, ChannelEngine, STORE_WAIT, artifacts::ArtifactWriter};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{
    AttachmentDescriptor, AttachmentFile, AttachmentFileSpec, AttachmentId, AttachmentMediaType,
    ChannelId, ChannelMessage, ChannelResponse, MAX_ID_BYTES, MAX_UNPOSTED_ATTACHMENT_BYTES,
    ParticipantId,
};
use rusqlite::{OptionalExtension, Row, Transaction, params};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Instant,
};

const GIB: u64 = 1 << 30;
const MAX_ACTIVE: usize = 4;
const MAX_RETAINED: u64 = 32 * GIB;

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
pub(in crate::channels) struct ActiveUploads {
    bulk: Vec<Arc<Reservation>>,
    legacy: Vec<AttachmentId>,
}
impl ActiveUploads {
    fn contains(&self, channel: &ChannelId, principal: &str, key: &str) -> bool {
        self.bulk
            .iter()
            .any(|r| &r.channel == channel && r.principal == principal && r.key == key)
    }
}

struct LegacyPermit(AttachmentId, Arc<Mutex<ActiveUploads>>);
impl Drop for LegacyPermit {
    fn drop(&mut self) {
        self.1.lock().unwrap().legacy.retain(|id| id != &self.0);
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
            .bulk
            .retain(|r| !Arc::ptr_eq(r, &self.reservation));
    }
}

/// Bounded, sequential private file sink; a partial or dropped upload is never readable by ID.
pub struct FileUpload {
    writer: Box<ArtifactWriter>,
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
        self.resolve_routed(
            channel,
            id,
            access.workspace,
            access.admit,
            access.cancelled,
            |_| Ok(access.principal.to_owned()),
        )
    }

    pub(in crate::channels) fn resolve_routed(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        workspace: Option<&str>,
        admit: &dyn Fn(&str) -> Result<ChannelAuthority>,
        cancelled: &dyn Fn() -> bool,
        principal: impl Fn(&ChannelAuthority) -> Result<String>,
    ) -> Result<(AttachmentDescriptor, std::fs::File)> {
        use std::ops::ControlFlow;

        let authorize = |store: &Store| -> Result<(ParticipantId, String)> {
            let (_, caller) = store.file_access(channel, admit, workspace)?;
            let principal = principal(&caller)?;
            Ok((caller.actor.id, principal))
        };
        let open_ready = |store: &Store| {
            let (actor, principal) = authorize(store)?;
            store.open_stored_file(channel, id, &actor, &principal)
        };
        if let Some(ready) = self.with_file_store(cancelled, |store| open_ready(store))? {
            return Ok(ready);
        }

        self.clean_files(cancelled)?;
        let display_name = format!("{}.png", id.as_ref());
        let admission = self.with_file_store(cancelled, |store| {
            if let Some(ready) = open_ready(store)? {
                return Ok(ControlFlow::Break(ready));
            }
            let mut active = self.uploads.lock().unwrap();
            ensure!(
                active.legacy.len() + active.bulk.len() < MAX_ACTIVE && !active.legacy.contains(id),
                "file materialization busy"
            );
            active.legacy.push(id.clone());
            drop(active);
            let permit = LegacyPermit(id.clone(), self.uploads.clone());
            let ChannelResponse::Attachment { attachment, bytes } =
                store.attachment(channel, id)?
            else {
                unreachable!()
            };
            super::recovery_index::record(&store.connection, id.as_ref(), &display_name)?;
            Ok(ControlFlow::Continue((
                attachment,
                bytes,
                store.artifacts.clone(),
                permit,
            )))
        })?;
        let (mut attachment, bytes, artifacts, permit) = match admission {
            ControlFlow::Break(ready) => return Ok(ready),
            ControlFlow::Continue(materialization) => materialization,
        };
        let mut writer = artifacts.start(id.as_ref(), bytes.len() as u64, &display_name)?;
        writer.write_all(&bytes)?;
        let (mut published, sha256) = writer.finish_computed()?;
        let (reader, metadata) = artifacts.open_reader(id.as_ref(), &display_name)?;
        ensure!(
            &crate::channels::artifacts::file_stamp(&metadata) == published.stamp(),
            "attachment snapshot changed"
        );
        attachment.file = Some(AttachmentFile {
            display_name,
            mime_type: "image/png".into(),
            session_id: self.session_id.clone(),
            host_path: published.path().to_owned(),
            sha256,
            download_only: false,
        });
        self.with_file_store(cancelled, |store| {
            authorize(store)?;
            let tx = store.connection.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO channel_files(id,channel_id,descriptor,byte_len,legacy_id,stamp)
                 SELECT a.id,a.channel_id,?3,?4,a.id,?5 FROM attachments a
                 LEFT JOIN staged_attachments s ON a.id=s.id WHERE a.id=?1 AND a.channel_id=?2
                 AND (s.expires_ms IS NULL OR s.expires_ms>?6)",
                params![
                    id.as_ref(),
                    channel.as_ref(),
                    serde_json::to_string(&attachment)?,
                    attachment.byte_len,
                    published.stamp().as_slice(),
                    unix_time_ms()?
                ],
            )?;
            ensure!(inserted == 1, "channel attachment expired");
            published.retain();
            tx.commit()?;
            Ok(())
        })?;
        drop(permit);
        Ok((attachment, reader))
    }

    /// Recheck the admitted channel's current read or compose ACL, without resolving the file again.
    pub(crate) fn check_file_access(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        compose: bool,
        deadline: Instant,
    ) -> Result<()> {
        self.with_available_store(
            deadline.min(Instant::now() + STORE_WAIT),
            access.cancelled,
            |writer| {
                let store = writer.store.as_mut().unwrap();
                if compose {
                    store.file_sender(access, channel)?;
                } else {
                    store.file_access(channel, access.admit, access.workspace)?;
                }
                Ok(())
            },
        )
    }

    /// Reserve bounded staging under the authenticated caller. Opens no caller-supplied path.
    pub fn begin_file(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
        spec: AttachmentFileSpec,
    ) -> Result<FileUploadStart> {
        use std::ops::ControlFlow;
        spec.validate()?;
        valid_scope(access, key)?;
        let spec_hash: [u8; 32] = Sha256::digest(serde_json::to_vec(&spec)?).into();
        self.with_file_store(access.cancelled, |store| store.file_sender(access, channel))?;
        self.clean_files(access.cancelled)?;
        let admission = self.with_file_store(access.cancelled, |store| {
            let actor = store.file_sender(access, channel)?;
            if let Some((descriptor, hash)) = store.finalized(access, channel, key)? {
                ensure!(
                    hash == spec_hash,
                    "transfer key conflicts with finalized metadata"
                );
                return Ok(ControlFlow::Break(descriptor));
            }
            {
                let active = self.uploads.lock().unwrap();
                ensure!(
                    !active.contains(channel, access.principal, key),
                    "transfer already active"
                );
                ensure!(
                    active.bulk.len() + active.legacy.len() < MAX_ACTIVE,
                    "file transfer concurrency exhausted"
                );
            }
            store.connection.execute(
                "DELETE FROM channel_files WHERE channel_id=?1 AND principal=?2
                 AND transfer_key=?3 AND expires_ms<=?4",
                params![channel.as_ref(), access.principal, key, unix_time_ms()?],
            )?;
            store.admit_capacity(spec.byte_len, spec.byte_len)?;
            let id = AttachmentId(new_id());
            super::recovery_index::record(&store.connection, id.as_ref(), &spec.display_name)?;
            let reservation = Arc::new(Reservation {
                id,
                channel: channel.clone(),
                principal: access.principal.to_owned(),
                key: key.to_owned(),
                bytes: spec.byte_len,
            });
            self.uploads.lock().unwrap().bulk.push(reservation.clone());
            let permit = Permit {
                reservation,
                active: self.uploads.clone(),
            };
            Ok(ControlFlow::Continue((
                store.artifacts.clone(),
                permit,
                actor,
            )))
        })?;
        let (artifacts, permit, actor) = match admission {
            ControlFlow::Break(descriptor) => return Ok(FileUploadStart::Ready(descriptor)),
            ControlFlow::Continue(reservation) => reservation,
        };
        let writer = artifacts.start(
            permit.reservation.id.as_ref(),
            spec.byte_len,
            &spec.display_name,
        )?;
        Ok(FileUploadStart::Write(FileUpload {
            writer: Box::new(writer),
            permit,
            actor,
            spec,
            spec_hash,
        }))
    }

    /// Recheck authority and observe the scoped transfer without starting or replaying it.
    pub fn file_status(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
    ) -> Result<FileUploadStatus> {
        valid_scope(access, key)?;
        self.with_file_store(access.cancelled, |store| {
            store.file_access(channel, access.admit, access.workspace)?;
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
        ensure!(
            Arc::ptr_eq(&self.uploads, &permit.active)
                && access.principal == permit.reservation.principal
                && !(access.cancelled)(),
            "transfer authority expired"
        );
        let mut published = writer.finish(expected_sha256)?;
        self.with_file_store(access.cancelled, |store| {
            let r = &permit.reservation;
            ensure!(store.file_sender(access, &r.channel)? == actor, "transfer sender changed");
            let file = AttachmentFile {
                session_id: store.session_id.clone(),
                host_path: published.path().to_owned(),
                display_name: spec.display_name,
                mime_type: spec.mime_type,
                sha256: expected_sha256.to_owned(),
                download_only: spec.download_only,
            };
            file.validate()?;
            let attachment = AttachmentDescriptor {
                id: r.id.clone(),
                byte_len: spec.byte_len.try_into()?,
                media_type: AttachmentMediaType::File,
                alt_text: spec.alt_text,
                file: Some(file),
            };
            let now = unix_time_ms()?;
            let tx = store.connection.transaction()?;
            tx.execute(
                "INSERT INTO channel_files(id,channel_id,descriptor,byte_len,principal,actor,transfer_key,spec_hash,expires_ms,stamp)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![r.id.as_ref(), r.channel.as_ref(), serde_json::to_string(&attachment)?,
                    r.bytes, r.principal, actor.as_ref(), r.key, spec_hash, staging_expiry(now)?, published.stamp().as_slice()],
            )?;
            published.retain();
            tx.commit()?;
            drop(permit);
            Ok(attachment)
        })
    }

    fn with_file_store<T>(
        &self,
        cancelled: &dyn Fn() -> bool,
        work: impl FnOnce(&mut Store) -> Result<T>,
    ) -> Result<T> {
        self.with_available_store(Instant::now() + STORE_WAIT, cancelled, |writer| {
            work(writer.store.as_mut().unwrap())
        })
    }

    /// Reclaim expired snapshots after ordinary request or bulk admission.
    pub(in crate::channels) fn clean_files(&self, cancelled: &dyn Fn() -> bool) -> Result<()> {
        let Ok(_lane) = self.file_cleanup.try_lock() else {
            return Ok(());
        };
        let (artifacts, batch) = self.with_file_store(cancelled, |store| {
            store.reclaim_files()?;
            let active_ids = {
                let active = self.uploads.lock().unwrap();
                active
                    .bulk
                    .iter()
                    .map(|r| &r.id)
                    .chain(&active.legacy)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let batch = super::recovery_index::batch(&store.connection, |id| {
                active_ids.iter().any(|active| active.as_ref() == id)
            })?;
            Ok((store.artifacts.clone(), batch))
        })?;
        if !batch.is_empty() {
            for entry in &batch {
                entry.unlink(&artifacts)?;
            }
            artifacts.sync_removals()?;
            self.with_file_store(cancelled, |store| {
                super::recovery_index::ack(&mut store.connection, &batch)
            })?;
        }
        Ok(())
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
    pub(super) fn file_access(
        &self,
        channel: &ChannelId,
        admit: &dyn Fn(&str) -> Result<ChannelAuthority>,
        workspace: Option<&str>,
    ) -> Result<(super::StoredChannel, ChannelAuthority)> {
        let (record, authority) = self.access(channel, &admit, workspace)?;
        record.require_shared()?;
        ensure!(
            workspace.is_none_or(|w| w == record.workspace_id),
            crate::channels::ChannelAccessLost
        );
        Ok((record, authority))
    }

    fn file_sender(&self, access: &FileAccess<'_>, channel: &ChannelId) -> Result<ParticipantId> {
        let (record, authority) = self.file_access(channel, access.admit, access.workspace)?;
        self.require_compose(channel, &record, &authority)?;
        Ok(authority.actor.id)
    }

    fn finalized(
        &self,
        access: &FileAccess<'_>,
        channel: &ChannelId,
        key: &str,
    ) -> Result<Option<(AttachmentDescriptor, [u8; 32])>> {
        Ok(self.connection.query_row(
            "SELECT descriptor,spec_hash FROM channel_files WHERE channel_id=?1 AND principal=?2
             AND transfer_key=?3 AND (expires_ms IS NULL OR expires_ms>?4)",
            params![channel.as_ref(), access.principal, key, unix_time_ms()?],
            |row| Ok((json(row, 0)?, row.get(1)?)),
        ).optional()?)
    }

    pub(super) fn admit_capacity(&self, staged_bytes: u64, retained_bytes: u64) -> Result<()> {
        let (pending, count) = {
            let active = self.uploads.lock().unwrap();
            (
                active.bulk.iter().map(|r| r.bytes).sum::<u64>(),
                active.bulk.len() as u64,
            )
        };
        self.check_capacity(staged_bytes + pending, retained_bytes + pending, count + 1)
    }

    fn check_capacity(&self, staged_bytes: u64, retained_bytes: u64, files: u64) -> Result<()> {
        let (total, count, staged, unposted): (u64, u64, u64, u64) = self.connection.query_row(
            "SELECT total_bytes,total_files,staged_bytes,staged_files FROM channel_file_budget WHERE singleton=1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        ensure!(
            total.saturating_add(retained_bytes) <= MAX_RETAINED
                && count.saturating_add(files) <= 65536,
            "retained attachment capacity exhausted"
        );
        ensure!(
            staged.saturating_add(staged_bytes) <= MAX_UNPOSTED_ATTACHMENT_BYTES
                && unposted.saturating_add(files) <= 4096,
            "staged attachment capacity exhausted"
        );
        Ok(())
    }

    pub(super) fn reclaim_files(&mut self) -> Result<()> {
        let tx = self.connection.transaction()?;
        let now = unix_time_ms()?;
        let reclaimed = super::reclaim_staged_attachments(&tx, now, u64::MAX)?;
        if reclaimed != 0 {
            tx.execute(
                "UPDATE attachment_budget SET unposted_bytes=unposted_bytes-?1 WHERE singleton=1",
                [reclaimed],
            )?;
        }
        tx.execute(
            "DELETE FROM channel_files WHERE id IN (SELECT id FROM channel_files WHERE expires_ms<=?1
             ORDER BY expires_ms,id LIMIT 128)",
            [now],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn open_stored_file(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        actor: &ParticipantId,
        principal: &str,
    ) -> Result<Option<(AttachmentDescriptor, std::fs::File)>> {
        self.stored_file(channel, id, actor, principal)?
            .map(|(attachment, stamp)| {
                let file = attachment
                    .file
                    .as_ref()
                    .context("missing attachment file metadata")?;
                let reader = self.artifacts.open_snapshot(
                    &attachment.id,
                    file,
                    attachment.byte_len,
                    &stamp,
                )?;
                Ok((attachment, reader))
            })
            .transpose()
    }

    pub(super) fn stored_file(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        actor: &ParticipantId,
        principal: &str,
    ) -> Result<Option<(AttachmentDescriptor, [u8; 40])>> {
        let stored = self.query_stored_file(channel, id, actor, principal, |row| {
            Ok((json::<AttachmentDescriptor>(row, 0)?, row.get(1)?))
        })?;
        if let Some((attachment, _)) = &stored {
            ensure!(
                &attachment.id == id
                    && attachment
                        .file
                        .as_ref()
                        .is_some_and(|file| file.session_id == self.session_id),
                "attachment snapshot identity changed"
            );
        }
        Ok(stored)
    }

    pub(super) fn query_stored_file<T>(
        &self,
        channel: &ChannelId,
        id: &AttachmentId,
        actor: &ParticipantId,
        principal: &str,
        read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
        Ok(self.connection.query_row(
            "SELECT f.descriptor,f.stamp FROM channel_files f LEFT JOIN staged_attachments s ON f.legacy_id=s.id
             WHERE f.channel_id=?1 AND f.id=?2 AND (s.expires_ms IS NULL OR s.expires_ms>?3)
             AND (f.expires_ms IS NULL OR (f.expires_ms>?3 AND f.actor=?4 AND f.principal=?5))",
            params![channel.as_ref(), id.as_ref(), unix_time_ms()?, actor.as_ref(), principal],
            read,
        ).optional()?)
    }
}

/// Return the durable file principal for the authenticated caller. An agent
/// must have an exact binding for the same launch as the admitted authority.
pub(in crate::channels) fn file_principal<'a>(
    authority: &'a ChannelAuthority,
    exact_binding: Option<(&str, u64)>,
) -> Result<std::borrow::Cow<'a, str>> {
    use bkpr_protocol::channels::ParticipantKind;

    match authority.actor.kind {
        ParticipantKind::User => Ok(authority.actor.id.as_ref().into()),
        ParticipantKind::System => anyhow::bail!("the backend does not transfer files"),
        ParticipantKind::Agent => {
            let (launch, generation) = exact_binding
                .filter(|(launch, _)| authority.launch_id.as_deref() == Some(*launch))
                .context("channel attachment unavailable")?;
            Ok(crate::channels::agent_mention_id(launch, generation).into())
        }
    }
}

pub(super) fn promote_file<'a>(
    tx: &Transaction<'_>,
    channel: &ChannelId,
    id: &AttachmentId,
    actor: &ParticipantId,
    now: u64,
    principal: impl FnOnce() -> Option<&'a str>,
) -> Result<bool> {
    {
        let mut lookup = tx.prepare(
            "SELECT expires_ms,actor,principal FROM channel_files
             WHERE id=?1 AND channel_id=?2 AND legacy_id IS NULL",
        )?;
        let mut rows = lookup.query(params![id.as_ref(), channel.as_ref()])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let Some(expiry) = row.get::<_, Option<u64>>(0)? else {
            return Ok(true);
        };
        ensure!(
            expiry > now
                && row.get_ref(1)?.as_str()? == actor.as_ref()
                && principal() == Some(row.get_ref(2)?.as_str()?),
            "channel attachment unavailable"
        );
    }
    tx.execute(
        "UPDATE channel_files SET expires_ms=NULL WHERE id=?1",
        [id.as_ref()],
    )?;
    Ok(true)
}

pub(super) fn compatible_read(
    mut response: ChannelResponse,
    supports_files: bool,
    supports_events: bool,
) -> Result<ChannelResponse> {
    if !supports_events {
        let legacy = |entry: &mut ChannelMessage| {
            if entry.message.event.take().is_some() {
                entry.message.author.kind = bkpr_protocol::channels::ParticipantKind::Agent;
            }
        };
        match &mut response {
            ChannelResponse::Message { message } => legacy(message),
            ChannelResponse::History { messages, .. } => messages.iter_mut().for_each(legacy),
            _ => unreachable!(),
        }
    }
    if !supports_files {
        let legacy = |message: &mut ChannelMessage| -> Result<()> {
            for attachment in &mut message.attachments {
                ensure!(
                    attachment.media_type == AttachmentMediaType::Png,
                    "channel contains file attachments; upgrade this client to read them"
                );
                attachment.file = None;
            }
            Ok(())
        };
        match &mut response {
            ChannelResponse::Message { message } => legacy(message)?,
            ChannelResponse::History { messages, .. } => {
                messages.iter_mut().try_for_each(legacy)?
            }
            _ => unreachable!(),
        }
    }
    Ok(response)
}
