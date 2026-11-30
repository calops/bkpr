use super::*;
use crate::channels::{FileAccess, FileUploadStart, FileUploadStatus};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

fn spec(bytes: u64) -> AttachmentFileSpec {
    AttachmentFileSpec {
        display_name: "same name.pdf".into(),
        mime_type: "application/pdf".into(),
        byte_len: bytes,
        download_only: false,
        alt_text: None,
    }
}

fn capture(
    f: &Fixture,
    actor: &Participant,
    channel: &ChannelId,
    key: &str,
    bytes: &[u8],
) -> Result<AttachmentDescriptor> {
    let access = FileAccess {
        principal: if actor.id == f.a.id {
            "launch-a:1"
        } else {
            actor.id.as_ref()
        },
        workspace: None,
        admit: &|ws| f.authority(actor, ws),
        cancelled: &|| false,
    };
    let FileUploadStart::Write(mut upload) =
        f.engine
            .begin_file(&access, channel, key, spec(bytes.len() as u64))?
    else {
        anyhow::bail!("duplicate fixture key")
    };
    upload.write_all(bytes)?;
    f.engine
        .finish_file(&access, upload, &format!("{:x}", Sha256::digest(bytes)))
}

#[test]
fn posted_snapshots_preserve_exact_bytes_after_recovery_and_check_each_reader() {
    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let other = f.create(
        &f.user,
        OTHER_WORKSPACE,
        MembershipMode::WorkspaceWide,
        Vec::new(),
        quiet(),
    );
    let source = f.root.path().join("selected.pdf");
    fs::write(&source, b"PDF\0snapshot").unwrap();
    let descriptor = capture(&f, &f.a, &channel, "capture", &fs::read(&source).unwrap()).unwrap();
    fs::write(&source, b"different bytes").unwrap();
    fs::remove_file(&source).unwrap();
    let empty = capture(&f, &f.a, &channel, "empty", b"").unwrap();
    let f = f.reopen();
    let resolve = |channel: &ChannelId, id: &AttachmentId| ChannelRequest::ResolveAttachment {
        channel_id: channel.clone(),
        attachment_id: id.clone(),
    };
    assert_ne!(
        empty.file.as_ref().unwrap().host_path,
        descriptor.file.as_ref().unwrap().host_path
    );
    assert!(
        f.request(resolve(&channel, &descriptor.id)).is_err(),
        "another reader cannot see unposted staging"
    );
    let mut post = post("attach-only");
    post.text.clear();
    post.attachments = vec![descriptor.id.clone(), empty.id.clone()];
    let agent_post = |post, generation| {
        f.engine
            .request_routed(
                send(&channel, post),
                |ws, _| f.authority(&f.a, ws),
                |_| true,
                || false,
                crate::channels::ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: Some(("launch-a", generation)),
                    publish: &|_| {},
                    binding_live: &|_, _| true,
                    direct_peer: &|_| Ok(None),
                    fence_user_mentions: &|_, _| unreachable!(),
                },
            )
            .map(|(response, _)| response)
    };
    assert!(agent_post(post.clone(), 2).is_err());
    let mut partial = post.clone();
    partial.attachments[1] = AttachmentId("missing".into());
    assert!(agent_post(partial, 1).is_err());
    assert!(f.request(resolve(&channel, &descriptor.id)).is_err());
    assert!(f.as_actor(&f.user, send(&channel, post.clone())).is_err());
    assert!(f.as_actor(&f.a, send(&other, post.clone())).is_err());
    assert_eq!(
        posted(agent_post(post, 1).unwrap()).attachments,
        [descriptor.id.clone(), empty.id.clone()]
    );
    let f = f.reopen();
    let admit = |ws: &str| f.authority(&f.a, ws);
    let access = FileAccess {
        principal: "launch-a:1",
        workspace: None,
        admit: &admit,
        cancelled: &|| false,
    };
    assert!(
        matches!(f.engine.file_status(&access,&channel,"capture").unwrap(),FileUploadStatus::Ready(d) if d==descriptor)
    );
    assert!(
        matches!(f.engine.begin_file(&access,&channel,"capture",spec(12)).unwrap(),FileUploadStart::Ready(d) if d==descriptor)
    );
    assert!(
        f.engine
            .begin_file(&access, &channel, "capture", spec(0))
            .is_err()
    );
    let (d, mut reader) = f
        .engine
        .open_file(&access, &channel, &descriptor.id)
        .unwrap();
    assert_eq!(d, descriptor);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"PDF\0snapshot");
    assert_eq!(reader.metadata().unwrap().mode() & 0o777, 0o400);
    assert!(f.as_actor(&f.b, resolve(&channel, &descriptor.id)).is_err());
    assert!(f.request(resolve(&other, &descriptor.id)).is_err());
    f.request(ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members: vec![],
    })
    .unwrap();
    assert!(
        f.engine
            .open_file(&access, &channel, &descriptor.id)
            .is_err()
    );
    assert!(
        f.request(ChannelRequest::GetAttachment {
            channel_id: channel.clone(),
            attachment_id: descriptor.id.clone()
        })
        .is_err()
    );
    let ChannelResponse::History { messages: page, .. } =
        f.request(messages(&channel, None, 10)).unwrap()
    else {
        panic!("expected history")
    };
    let path = &descriptor.file.as_ref().unwrap().host_path;
    fs::remove_file(path).unwrap();
    fs::write(path, [0; 12]).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(f.request(resolve(&channel, &descriptor.id)).is_err());
    assert_eq!(page[0].attachments, [descriptor, empty]);
    let mut legacy = messages(&channel, None, 10);
    if let ChannelRequest::History {
        supports_file_attachments,
        ..
    } = &mut legacy
    {
        *supports_file_attachments = false
    }
    assert!(
        f.request(legacy)
            .unwrap_err()
            .to_string()
            .contains("upgrade")
    );
}

#[test]
fn incomplete_expired_and_uncommitted_uploads_do_not_escape_staging() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let admit = |ws: &str| f.authority(&f.user, ws);
    let access = FileAccess {
        principal: "session-user",
        workspace: None,
        admit: &admit,
        cancelled: &|| false,
    };
    let begin = |key, size| f.engine.begin_file(&access, &channel, key, spec(size));
    assert!(begin("oversize", (1 << 30) + 1).is_err());
    let FileUploadStart::Write(mut large) = begin("limit", 1 << 30).unwrap() else {
        panic!()
    };
    large.write_all(b"partial").unwrap();
    assert!(matches!(
        f.engine.file_status(&access, &channel, "limit").unwrap(),
        FileUploadStatus::Active
    ));
    assert!(begin("limit", 1 << 30).is_err());
    drop(large);
    assert!(matches!(
        f.engine.file_status(&access, &channel, "limit").unwrap(),
        FileUploadStatus::Missing
    ));
    let FileUploadStart::Write(mut invalid) = begin("attempt", 1).unwrap() else {
        panic!()
    };
    invalid.write_all(b"x").unwrap();
    assert!(
        f.engine
            .finish_file(&access, invalid, &"0".repeat(64))
            .is_err()
    );
    f.sql("CREATE TRIGGER reject_final BEFORE INSERT ON channel_files BEGIN SELECT RAISE(ABORT,'storage unavailable'); END;");
    assert!(capture(&f, &f.user, &channel, "failed", b"new file").is_err());
    f.sql("DROP TRIGGER reject_final");
    assert!(matches!(
        f.engine.file_status(&access, &channel, "failed").unwrap(),
        FileUploadStatus::Missing
    ));
    let expired = capture(&f, &f.user, &channel, "expired", b"a").unwrap();
    let path = expired.file.unwrap().host_path;
    f.sql("UPDATE channel_files SET expires_ms=0 WHERE expires_ms IS NOT NULL");
    assert!(f.engine.open_file(&access, &channel, &expired.id).is_err());
    let replacement = capture(&f, &f.user, &channel, "expired", b"different").unwrap();
    assert_ne!(expired.id, replacement.id);
    assert!(!path.exists());
    f.sql("UPDATE channel_file_budget SET total_bytes=34359738368");
    assert!(begin("full", 1).is_err());
    assert!(
        f.engine
            .open_file(&access, &channel, &replacement.id)
            .is_ok()
    );
}

#[test]
fn legacy_png_resolves_lazily_without_replacing_bounded_fetch() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let bytes = png();
    let png = uploaded(f.request(upload(&channel, bytes.clone())).unwrap());
    let mut post = post("png");
    post.attachments.push(png.id.clone());
    f.request(send(&channel, post)).unwrap();
    let f = f.reopen();
    let resolve = ChannelRequest::ResolveAttachment {
        channel_id: channel.clone(),
        attachment_id: png.id.clone(),
    };
    let ChannelResponse::AttachmentResolved { attachment } = f.request(resolve.clone()).unwrap()
    else {
        panic!()
    };
    assert_eq!(attachment.alt_text, png.alt_text);
    assert_eq!(
        fs::read(&attachment.file.as_ref().unwrap().host_path).unwrap(),
        bytes
    );
    assert_eq!(
        f.request(resolve).unwrap(),
        ChannelResponse::AttachmentResolved { attachment }
    );
    let mut history = messages(&channel, None, 1);
    if let ChannelRequest::History {
        supports_file_attachments,
        ..
    } = &mut history
    {
        *supports_file_attachments = false;
    }
    let ChannelResponse::History { messages, .. } = f.request(history).unwrap() else {
        panic!()
    };
    assert_eq!(messages[0].attachments, std::slice::from_ref(&png));
    assert_eq!(
        f.request(ChannelRequest::GetAttachment {
            channel_id: channel,
            attachment_id: png.id.clone()
        })
        .unwrap(),
        ChannelResponse::Attachment {
            attachment: png,
            bytes: bytes.into()
        }
    );
}

#[test]
#[ignore = "controlled disk workload: writes and verifies 1 GiB"]
fn exact_gibibyte_snapshot_survives_post_and_reopen() -> Result<()> {
    let length = MAX_FILE_ATTACHMENT_BYTES;
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let descriptor = {
        let access = FileAccess {
            principal: f.user.id.as_ref(),
            workspace: None,
            admit: &|ws| f.authority(&f.user, ws),
            cancelled: &|| false,
        };
        let FileUploadStart::Write(mut sink) =
            f.engine
                .begin_file(&access, &channel, "gibibyte", spec(length))?
        else {
            panic!("expected new upload")
        };
        let mut source = fs::File::open("/dev/urandom")?;
        let mut digest = Sha256::new();
        let mut chunk = [0; 64 * 1024];
        let start = std::time::Instant::now();
        for _ in 0..length / chunk.len() as u64 {
            source.read_exact(&mut chunk)?;
            digest.update(chunk.as_slice());
            sink.write_all(&chunk)?;
        }
        let sha256 = format!("{:x}", digest.finalize());
        let descriptor = f.engine.finish_file(&access, sink, &sha256)?;
        eprintln!(
            "generated, hashed, written and synced {length} bytes in {:?}",
            start.elapsed()
        );
        descriptor
    };
    let mut post = post("large");
    post.attachments.push(descriptor.id.clone());
    f.request(send(&channel, post))?;
    let f = f.reopen();
    let access = FileAccess {
        principal: f.user.id.as_ref(),
        workspace: None,
        admit: &|ws| f.authority(&f.user, ws),
        cancelled: &|| false,
    };
    let (_, mut reader) = f.engine.open_file(&access, &channel, &descriptor.id)?;
    let mut read_hash = Sha256::new();
    assert_eq!(std::io::copy(&mut reader, &mut read_hash)?, length);
    assert_eq!(
        format!("{:x}", read_hash.finalize()),
        descriptor.file.unwrap().sha256
    );
    eprintln!(
        "retained disk: {} bytes; SQLite: {} bytes",
        reader.metadata()?.blocks() * 512,
        f.root.path().join("channels.sqlite3").metadata()?.len()
    );
    Ok(())
}

#[test]
fn retained_quota_protects_reservations_and_reclaims_expired_pngs() -> Result<()> {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let sample = png();
    let existing = uploaded(f.request(upload(&channel, sample.clone()))?);
    let enabled = Cell::new(true);
    let access = FileAccess {
        principal: f.user.id.as_ref(),
        workspace: None,
        cancelled: &|| false,
        admit: &|ws| {
            let mut authority = f.authority(&f.user, ws)?;
            authority.writable = enabled.get();
            Ok(authority)
        },
    };
    f.sql("UPDATE channel_file_budget SET total_files=65535");
    let FileUploadStart::Write(writer) = f.engine.begin_file(&access, &channel, "slot", spec(0))?
    else {
        panic!("expected reservation")
    };
    assert!(f.request(upload(&channel, sample.clone())).is_err());
    // The PNG already reserved its eventual host snapshot.
    assert!(f.engine.open_file(&access, &channel, &existing.id).is_ok());
    enabled.set(false);
    let empty_hash = format!("{:x}", Sha256::digest([]));
    assert!(f.engine.finish_file(&access, writer, &empty_hash).is_err());
    enabled.set(true);
    assert!(matches!(
        f.engine.file_status(&access, &channel, "slot")?,
        FileUploadStatus::Missing
    ));
    capture(&f, &f.user, &channel, "take-slot", &[])?;
    assert!(f.request(upload(&channel, sample.clone())).is_err());
    f.sql("UPDATE staged_attachments SET expires_ms=0");
    assert!(matches!(
        f.request(upload(&channel, sample))?,
        ChannelResponse::AttachmentUploaded { .. }
    ));
    Ok(())
}
