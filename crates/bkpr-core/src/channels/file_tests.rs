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
fn legacy_upload_can_reclaim_expired_files_in_the_last_request_slot() -> Result<()> {
    use crate::channels::{MAX_REQUESTS, Permit};

    let f = Fixture::new();
    let channel = f.wide(quiet());
    let expired = capture(&f, &f.user, &channel, "old", b"old snapshot")?;
    let path = expired.file.unwrap().host_path;
    f.sql("UPDATE channel_files SET expires_ms=0");
    let _occupied = (1..MAX_REQUESTS)
        .map(|_| Permit::acquire(&f.engine.requests, MAX_REQUESTS))
        .collect::<Result<Vec<_>>>()?;

    let bytes = png();
    let attachment = uploaded(f.request(upload(&channel, bytes.clone()))?);
    assert!(!path.try_exists()?);
    assert_eq!(
        f.request(ChannelRequest::GetAttachment {
            channel_id: channel,
            attachment_id: attachment.id.clone(),
        })?,
        ChannelResponse::Attachment {
            attachment,
            bytes: bytes.into()
        }
    );
    Ok(())
}

#[test]
fn resolved_files_preserve_suffixes_and_only_sender_thumbnail_preferences() -> Result<()> {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let access = FileAccess {
        principal: f.user.id.as_ref(),
        workspace: None,
        admit: &|ws| f.authority(&f.user, ws),
        cancelled: &|| false,
    };
    let shell = b"#!/bin/sh\nexit\n".as_slice();
    let binary = b"\x7fELF".as_slice();
    let desktop = b"[Desktop Entry]\nType=Application\n".as_slice();
    let python = b"#!/usr/bin/env python3\nprint('fixture')\n".as_slice();
    for (name, suffix, mime, bytes, requested_only) in [
        (
            "Notes.MD",
            "md",
            "text/markdown",
            b"# Notes\n".as_slice(),
            false,
        ),
        (
            "Plan.Markdown",
            "markdown",
            "text/markdown",
            b"# Plan\n",
            false,
        ),
        ("Script.MD", "md", "text/markdown", shell, false),
        ("Launcher.Desktop", "desktop", "text/plain", desktop, false),
        ("Named.Exe", "exe", "text/plain", b"fixture", false),
        (
            "Metadata",
            "",
            "application/x-executable",
            b"fixture",
            false,
        ),
        ("Binary.TXT", "txt", "text/plain", binary, false),
        ("Script.PY", "py", "text/x-python", python, false),
        ("Private.py", "py", "text/x-python", python, true),
    ] {
        let mut upload_spec = spec(bytes.len() as u64);
        upload_spec.display_name = name.into();
        upload_spec.mime_type = mime.into();
        upload_spec.download_only = requested_only;
        let FileUploadStart::Write(mut writer) =
            f.engine.begin_file(&access, &channel, name, upload_spec)?
        else {
            panic!("expected new upload");
        };
        writer.write_all(bytes)?;
        let attachment =
            f.engine
                .finish_file(&access, writer, &format!("{:x}", Sha256::digest(bytes)))?;
        let mut message = post(name);
        message.attachments.push(attachment.id.clone());
        f.request(send(&channel, message))?;
        let (resolved, mut reader) = f.engine.open_file(&access, &channel, &attachment.id)?;
        assert_eq!(resolved, attachment);
        let file = resolved.file.unwrap();
        assert_eq!(file.display_name, name);
        let leaf = if suffix.is_empty() {
            attachment.id.as_ref().to_owned()
        } else {
            format!("{}.{suffix}", attachment.id.as_ref())
        };
        assert_eq!(file.host_path.file_name().unwrap(), leaf.as_str());
        assert_eq!(file.download_only, requested_only);
        assert_eq!(reader.metadata()?.mode() & 0o777, 0o400);
        let mut opened = Vec::new();
        reader.read_to_end(&mut opened)?;
        assert_eq!(opened, bytes);
    }
    Ok(())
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
    let FileUploadStart::Write(mut stream) = begin("partial", 16).unwrap() else {
        panic!()
    };
    stream.write_all(b"partial").unwrap();
    assert!(matches!(
        f.engine.file_status(&access, &channel, "partial").unwrap(),
        FileUploadStatus::Active
    ));
    assert!(begin("partial", 16).is_err());
    drop(stream);
    assert!(matches!(
        f.engine.file_status(&access, &channel, "partial").unwrap(),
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

#[test]
fn legacy_resolve_reuses_a_snapshot_committed_between_admissions() -> Result<()> {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let bytes = png();
    let legacy = uploaded(f.request(upload(&channel, bytes.clone()))?);
    let admit = |ws: &str| f.authority(&f.user, ws);
    let access = FileAccess {
        principal: f.user.id.as_ref(),
        workspace: None,
        admit: &admit,
        cancelled: &|| false,
    };
    let admitted = Cell::new(false);
    let winner = std::cell::OnceCell::new();
    let racing = FileAccess {
        admit: &|ws| {
            admitted.set(true);
            admit(ws)
        },
        cancelled: &|| {
            // Once the first lookup has released the store, let another resolve publish.
            if admitted.get() && winner.get().is_none() {
                let (descriptor, _) = f.engine.open_file(&access, &channel, &legacy.id).unwrap();
                winner.set(descriptor).unwrap();
            }
            false
        },
        ..access
    };
    let (descriptor, mut reader) = f.engine.open_file(&racing, &channel, &legacy.id)?;
    assert_eq!(winner.get(), Some(&descriptor));
    let mut resolved = Vec::new();
    reader.read_to_end(&mut resolved)?;
    assert_eq!(resolved, bytes);
    Ok(())
}

#[test]
fn transfer_status_uses_current_read_access_and_the_exact_scope() -> Result<()> {
    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let ChannelResponse::Channel { channel: other } = f.request(ChannelRequest::Create {
        workspace_id: WORKSPACE.into(),
        name: "other".into(),
        membership: MembershipMode::WorkspaceWide,
        members: Vec::new(),
        settings: quiet(),
    })?
    else {
        panic!("expected channel");
    };
    let ready = capture(&f, &f.a, &channel, "ready", &[])?;
    let writable = Cell::new(true);
    let access = FileAccess {
        principal: "launch-a:1",
        workspace: Some(WORKSPACE),
        admit: &|ws| {
            let mut authority = f.authority(&f.a, ws)?;
            authority.writable = writable.get();
            Ok(authority)
        },
        cancelled: &|| false,
    };
    let FileUploadStart::Write(active) =
        f.engine.begin_file(&access, &channel, "active", spec(0))?
    else {
        panic!("expected an active reservation");
    };

    writable.set(false);
    assert!(matches!(
        f.engine.file_status(&access, &channel, "ready")?,
        FileUploadStatus::Ready(descriptor) if descriptor == ready
    ));
    assert!(matches!(
        f.engine.file_status(&access, &channel, "active")?,
        FileUploadStatus::Active
    ));
    let rebound = FileAccess {
        principal: "launch-a:2",
        ..access
    };
    for key in ["ready", "active"] {
        assert!(matches!(
            f.engine.file_status(&rebound, &channel, key)?,
            FileUploadStatus::Missing
        ));
        assert!(matches!(
            f.engine.file_status(&access, &other.id, key)?,
            FileUploadStatus::Missing
        ));
    }

    for key in ["ready", "new"] {
        assert!(
            f.engine
                .begin_file(&access, &channel, key, spec(0))
                .is_err()
        );
    }
    let empty_hash = format!("{:x}", Sha256::digest([]));
    assert!(f.engine.finish_file(&access, active, &empty_hash).is_err());
    assert!(matches!(
        f.engine.file_status(&access, &channel, "active")?,
        FileUploadStatus::Missing
    ));
    f.request(ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members: Vec::new(),
    })?;
    assert!(matches!(
        f.engine.file_status(&access, &channel, "ready"),
        Err(error) if error.is::<ChannelAccessLost>()
    ));
    Ok(())
}
