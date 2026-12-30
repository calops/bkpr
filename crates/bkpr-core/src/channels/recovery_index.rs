use crate::channels::artifacts::{Artifacts, check_id};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};

const BATCH_SIZE: usize = 128;

/// Durably reserves both filesystem names before a writer may create either one.
pub(super) fn record(connection: &Connection, id: &str, display_name: &str) -> Result<()> {
    check_id(id)?;
    ensure!(
        connection.is_autocommit(),
        "channel file intent must commit before writing"
    );
    // Cleanup may still be using this ID outside the writer, until its row is acknowledged.
    let inserted = connection.execute(
        "INSERT INTO channel_file_pending(id,display_name)
         SELECT ?1,?2 WHERE (SELECT count(*) FROM channel_file_pending) < ?3
             AND NOT EXISTS(SELECT 1 FROM channel_files WHERE id=?1)
             AND NOT EXISTS(SELECT 1 FROM channel_file_unlinks WHERE id=?1)
             AND NOT EXISTS(SELECT 1 FROM channel_file_pending WHERE id=?1)",
        params![id, display_name, BATCH_SIZE],
    )?;
    ensure!(inserted == 1, "channel file recovery is pending");
    Ok(())
}

#[derive(Clone, Copy)]
enum Source {
    Pending,
    Unlinks,
}

/// Exact names eligible for cleanup while their recovery row still fences new writers.
pub(super) struct Cleanup {
    source: Source,
    id: String,
    display_name: String,
    retained_name: Option<String>,
}

impl Cleanup {
    /// Removes only uncommitted names. The caller must sync before acknowledging this item.
    pub(super) fn unlink(&self, artifacts: &Artifacts) -> Result<()> {
        let retained = match &self.retained_name {
            Some(name) => artifacts.same_leaf(&self.id, &self.display_name, name)?,
            None => false,
        };
        if matches!(self.source, Source::Pending) {
            // The no-clobber link fallback can leave both names for the same inode.
            artifacts.remove_pending(&self.id)?;
        }
        if !retained {
            artifacts.remove(&self.id, &self.display_name)?;
        }
        Ok(())
    }
}

/// Selects one bounded page from the recovery indexes without consuming its rows.
pub(super) fn batch(
    connection: &Connection,
    active: impl Fn(&str) -> bool,
) -> Result<Vec<Cleanup>> {
    let mut result = Vec::new();
    for (source, sql) in [
        (
            Source::Pending,
            "SELECT p.id,p.display_name,f.id IS NOT NULL,json_extract(f.descriptor,'$.file.display_name')
             FROM channel_file_pending p LEFT JOIN channel_files f ON f.id=p.id ORDER BY p.id LIMIT ?1",
        ),
        (
            Source::Unlinks,
            "SELECT p.id,p.display_name,f.id IS NOT NULL,json_extract(f.descriptor,'$.file.display_name')
             FROM channel_file_unlinks p LEFT JOIN channel_files f ON f.id=p.id ORDER BY p.id LIMIT ?1",
        ),
    ] {
        let limit = BATCH_SIZE - result.len();
        if limit == 0 {
            break;
        }
        let mut statement = connection.prepare(sql)?;
        let mut rows = statement.query([limit])?;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            if matches!(source, Source::Pending) && active(id) {
                continue;
            }
            result.push(Cleanup {
                source,
                id: id.to_owned(),
                display_name: row.get(1)?,
                retained_name: if row.get(2)? { Some(row.get(3)?) } else { None },
            });
        }
    }
    Ok(result)
}

/// Forgets the exact recovery rows only after their filesystem cleanup is durable.
pub(super) fn ack(connection: &mut Connection, items: &[Cleanup]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let tx = connection.transaction()?;
    {
        let mut pending =
            tx.prepare("DELETE FROM channel_file_pending WHERE id=?1 AND display_name=?2")?;
        let mut unlinks =
            tx.prepare("DELETE FROM channel_file_unlinks WHERE id=?1 AND display_name=?2")?;
        for item in items {
            match item.source {
                Source::Pending => &mut pending,
                Source::Unlinks => &mut unlinks,
            }
            .execute(params![item.id, item.display_name])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Reconciles only interrupted writes and committed deletions before admitting any writers.
pub(super) fn recover(connection: &mut Connection, artifacts: &Artifacts) -> Result<()> {
    loop {
        let items = batch(connection, |_| false)?;
        if items.is_empty() {
            return Ok(());
        }
        for item in &items {
            item.unlink(artifacts)?;
        }
        artifacts.sync_removals()?;
        ack(connection, &items)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::{
        ChannelAuthority, ChannelEngine, FileAccess,
        store::{
            APPLICATION_ID, ATTACHMENT_STAGING_SCHEMA, PRESETS, STORE_VERSION, Store,
            WAKE_QUEUE_SCHEMA, insert_channel, open_channel_database,
        },
    };
    use bkpr_protocol::channels::{
        AttachmentDescriptor, AttachmentId, AttachmentMediaType, ChannelId, ChannelResponse,
        Participant, ParticipantId, ParticipantKind,
    };
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
        path::{Path, PathBuf},
    };
    use uuid::Uuid;

    fn root() -> Result<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?)
    }

    fn v18(root: &Path) -> Result<(ChannelId, AttachmentDescriptor, Vec<u8>)> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header()?.write_image_data(&[24, 42, 71])?;
        let channel = ChannelId("legacy-channel".into());
        let attachment = AttachmentDescriptor {
            id: AttachmentId(Uuid::new_v4().to_string()),
            media_type: AttachmentMediaType::Png,
            alt_text: Some("legacy image".into()),
            byte_len: png.len().try_into()?,
            file: None,
        };
        // Build the pre-file schema rather than relabeling a freshly migrated database.
        let (_, mut connection, empty) = open_channel_database(root, true)?.unwrap();
        assert!(empty);
        let tx = connection.transaction()?;
        for schema in [
            include_str!("schema.sql"),
            include_str!("wakes.sql"),
            ATTACHMENT_STAGING_SCHEMA,
            include_str!("catalog.sql"),
            WAKE_QUEUE_SCHEMA,
            include_str!("direct.sql"),
            "ALTER TABLE catalog_events ADD COLUMN role_archive INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE notification_work ADD COLUMN read_at INTEGER;
             ALTER TABLE notification_work ADD COLUMN acknowledged_at INTEGER;
             ALTER TABLE notification_work ADD COLUMN attention_posted_ms INTEGER;
             ALTER TABLE notification_work ADD COLUMN attention_origin TEXT;
             CREATE INDEX pending_channel_attention ON notification_work(attention_posted_ms,message_id)
                 WHERE pending=1 AND launch_id IS NULL;",
            include_str!("role_threads.sql"),
        ] {
            tx.execute_batch(schema)?;
        }
        insert_channel(
            &tx,
            &channel,
            "legacy-workspace",
            "#desk",
            true,
            PRESETS[0].1,
        )?;
        tx.execute(
            "INSERT INTO attachments(id,channel_id,descriptor,bytes) VALUES(?1,?2,?3,?4)",
            params![
                attachment.id.as_ref(),
                channel.as_ref(),
                serde_json::to_string(&attachment)?,
                png
            ],
        )?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", 18)?;
        tx.commit()?;
        Ok((channel, attachment, png))
    }

    fn publish(artifacts: &Artifacts, id: &str, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let mut writer = artifacts.start(id, bytes.len() as u64, name)?;
        writer.write_all(bytes)?;
        let mut published = writer.finish(&format!("{:x}", Sha256::digest(bytes)))?;
        let path = published.path().to_owned();
        published.retain();
        Ok(path)
    }

    fn resolve(
        root: &Path,
        channel: &ChannelId,
        id: &AttachmentId,
    ) -> Result<AttachmentDescriptor> {
        let engine = ChannelEngine::new(root.to_owned());
        let access = FileAccess {
            principal: "reader",
            workspace: None,
            admit: &|workspace| {
                assert_eq!(workspace, "legacy-workspace");
                Ok(ChannelAuthority {
                    author_harness: None,
                    author_model: None,
                    actor: Participant {
                        id: ParticipantId("reader".into()),
                        kind: ParticipantKind::User,
                        display_name: "Reader".into(),
                    },
                    launch_id: None,
                    workspace_open: true,
                    workspace_name: None,
                    writable: true,
                    participants: Vec::new(),
                })
            },
            cancelled: &|| false,
        };
        Ok(engine.open_file(&access, channel, id)?.0)
    }

    #[test]
    fn startup_replays_only_tracked_names_and_preserves_v18_blobs() -> Result<()> {
        let root = root()?;
        let (channel, legacy, bytes) = v18(root.path())?;
        let store = Store::open(root.path())?;
        assert_eq!(
            store
                .connection
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            STORE_VERSION
        );
        assert_eq!(
            store
                .connection
                .pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))?,
            3, // SQLite EXTRA: sync the directory after deleting the commit journal.
        );
        let id = legacy.id.as_ref();
        record(&store.connection, id, "abandoned.png")?;
        let final_path = publish(&store.artifacts, id, "abandoned.png", &bytes)?;
        let directory = final_path.parent().unwrap();
        let pending = directory.join(format!(".pending-{id}"));
        fs::hard_link(&final_path, &pending)?;
        let unrelated = directory.join("untracked");
        fs::write(&unrelated, b"outside recovery index")?;
        drop(store);

        let store = Store::open(root.path())?;
        assert!(!pending.exists());
        assert!(!final_path.exists());
        assert_eq!(
            store.attachment(&channel, &legacy.id)?,
            ChannelResponse::Attachment {
                attachment: legacy.clone(),
                bytes: bytes.clone().into(),
            },
        );
        assert!(batch(&store.connection, |_| false)?.is_empty());
        drop(store);

        let resolved = resolve(root.path(), &channel, &legacy.id)?;
        let path = resolved.file.unwrap().host_path;

        let store = Store::open(root.path())?;
        assert_eq!(fs::read(path)?, bytes);
        assert_eq!(fs::read(unrelated)?, b"outside recovery index");
        assert!(batch(&store.connection, |_| false)?.is_empty());
        Ok(())
    }

    #[test]
    fn stale_rows_keep_only_the_exact_committed_leaf() -> Result<()> {
        let root = root()?;
        let (channel, legacy, bytes) = v18(root.path())?;
        let resolved = resolve(root.path(), &channel, &legacy.id)?;
        let store = Store::open(root.path())?;
        assert!(batch(&store.connection, |_| false)?.is_empty());
        let path = &resolved.file.as_ref().unwrap().host_path;
        let id = legacy.id.as_ref();
        store.connection.execute(
            "INSERT INTO channel_file_pending VALUES(?1,'wrong.bin')",
            [id],
        )?;
        let wrong = publish(&store.artifacts, id, "wrong.bin", b"wrong snapshot")?;
        store.connection.execute(
            "INSERT INTO channel_file_unlinks VALUES(?1,'other-name.PNG')",
            [id],
        )?;
        drop(store);

        let store = Store::open(root.path())?;
        assert!(!wrong.exists());
        assert_eq!(fs::read(path)?, bytes);
        assert!(batch(&store.connection, |_| false)?.is_empty());
        drop(store);
        assert_eq!(resolve(root.path(), &channel, &legacy.id)?, resolved);
        Ok(())
    }

    #[test]
    fn recovery_indexes_fence_active_writers_and_retry_failed_cleanup() -> Result<()> {
        let root = root()?;
        let store = Store::open(root.path())?;
        let id = Uuid::new_v4().to_string();
        assert!(record(&store.connection, "not-a-uuid", "payload.bin").is_err());
        record(&store.connection, &id, "payload.bin")?;
        assert!(record(&store.connection, &id, "renamed.bin").is_err());
        assert!(batch(&store.connection, |active| active == id)?.is_empty());
        let published = publish(&store.artifacts, &id, "payload.bin", b"unfinished")?;
        let pending = published.with_file_name(format!(".pending-{id}"));
        symlink(&published, &pending)?;
        drop(store);

        assert!(Store::open(root.path()).is_err());
        assert!(published.exists());
        fs::remove_file(pending)?;
        let store = Store::open(root.path())?;
        assert!(!published.exists());
        assert!(batch(&store.connection, |_| false)?.is_empty());
        Ok(())
    }

    #[test]
    fn startup_drains_multiple_pages_and_removes_a_partial_staging_file() -> Result<()> {
        let root = root()?;
        let store = Store::open(root.path())?;
        let last_id = Uuid::from_u128(BATCH_SIZE as u128).to_string();
        let expired = publish(&store.artifacts, &last_id, "old.bin", b"expired snapshot")?;
        for i in 0..=BATCH_SIZE {
            store.connection.execute(
                "INSERT INTO channel_file_unlinks VALUES(?1,'old.bin')",
                [Uuid::from_u128(i as u128).to_string()],
            )?;
        }
        assert!(record(&store.connection, &last_id, "new.bin").is_err());
        let pending_id = Uuid::new_v4().to_string();
        record(&store.connection, &pending_id, "upload.bin")?;
        let pending = expired.with_file_name(format!(".pending-{pending_id}"));
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&pending)?
            .write_all(b"partial upload")?;
        assert_eq!(batch(&store.connection, |_| false)?.len(), BATCH_SIZE);
        drop(store);

        let store = Store::open(root.path())?;
        assert!(!pending.exists());
        assert!(!expired.exists());
        assert!(batch(&store.connection, |_| false)?.is_empty());
        Ok(())
    }
}
