use super::*;
use crate::channels::artifacts::DISK_RESERVE;
use bkpr_protocol::channels::AttachmentMediaType;
use std::{fs, os::unix::fs::PermissionsExt};

fn fixture() -> Result<(tempfile::TempDir, Store, ChannelId, Vec<u8>)> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut store = Store::open(root.path())?;
    let channel = ChannelId(new_id());
    let tx = store.connection.transaction()?;
    insert_channel(&tx, &channel, "workspace", "#test", true, PRESETS[0].1)?;
    tx.commit()?;

    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    encoder.write_header()?.write_image_data(&[24, 42, 71])?;
    Ok((root, store, channel, bytes))
}

fn png_upload(bytes: &[u8]) -> AttachmentUpload {
    AttachmentUpload {
        media_type: AttachmentMediaType::Png,
        alt_text: Some("Exact PNG".into()),
        bytes: bytes.to_vec(),
    }
}

fn tracked_bytes(store: &Store) -> Result<(u64, u64)> {
    Ok(store.connection.query_row(
        "SELECT unposted_bytes,total_bytes FROM attachment_budget,channel_file_budget",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

#[test]
fn png_preflight_rejects_low_space_and_unwritten_bulk_bytes_on_its_device() -> Result<()> {
    let (root, mut store, channel, bytes) = fixture()?;
    let database = root.path().join(STORE_NAME);
    let device = fs::metadata(&database)?.dev();
    assert!(Arc::ptr_eq(
        &store.database_volume,
        &DiskVolume::shared(device)
    ));
    let available = DISK_RESERVE + bytes.len() as u64;
    let low = store
        .upload(&channel, png_upload(&bytes), |path| {
            assert_eq!(path, database.as_path());
            Ok(available - 1)
        })
        .unwrap_err();
    assert_eq!(low.to_string(), "insufficient free disk for attachment");

    // Reserve one bulk byte on the actual device without writing any payload.
    let _bulk = store
        .artifacts
        .start_with_probe(&new_id(), 1, "pending.bin", |file| {
            assert_eq!(file.metadata()?.dev(), device);
            Ok(u64::MAX)
        })?;
    let shared = store
        .upload(&channel, png_upload(&bytes), |_| Ok(available))
        .unwrap_err();
    assert_eq!(shared.to_string(), "insufficient free disk for attachment");
    assert_eq!(tracked_bytes(&store)?, (0, 0));
    Ok(())
}

#[test]
fn png_commit_accounts_for_overlapping_probes_but_rollback_releases_bytes() -> Result<()> {
    let (_root, mut store, channel, bytes) = fixture()?;
    // Use an isolated budget for exact-byte assertions despite parallel tests.
    let bulk_device = u64::MAX - 2;
    store.database_volume = DiskVolume::shared(bulk_device);
    let bulk = DiskVolume::shared(bulk_device);
    let length = bytes.len() as u64;
    let available = DISK_RESERVE + length + 1;

    store
        .connection
        .pragma_update(None, "defer_foreign_keys", true)?;
    let after_rollback = bulk.reserve(length + 1, || {
        let missing = ChannelId(new_id());
        let failure = store
            .upload(&missing, png_upload(&bytes), |_| Ok(available))
            .unwrap_err();
        assert!(matches!(
            failure.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        ));
        Ok(available)
    })?;
    drop(after_rollback);
    assert_eq!(tracked_bytes(&store)?, (0, 0));

    let mut receipt = None;
    let stale = bulk.reserve(2, || {
        receipt = Some(store.upload(&channel, png_upload(&bytes), |_| Ok(available))?);
        Ok(available)
    });
    assert!(stale.is_err());
    let Some(ChannelResponse::AttachmentUploaded { attachment }) = receipt else {
        panic!("expected a committed PNG before the bulk probe returned");
    };
    drop(bulk.reserve(1, || Ok(available - length))?);
    assert_eq!(tracked_bytes(&store)?, (length, length * 2));
    assert_eq!(
        store.attachment(&channel, &attachment.id)?,
        ChannelResponse::Attachment {
            attachment,
            bytes: bytes.into(),
        }
    );
    Ok(())
}
