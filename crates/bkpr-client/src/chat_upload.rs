use super::{Chat, Draft, Send};
use crate::{
    app::{chat_draft::DraftAttachment, composer_files::DraftFile},
    channel_files::TransferClient,
    transport::Endpoint,
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{
    AttachmentId, ChannelId, ChannelRequest, MAX_ATTACHMENTS, MAX_UNPOSTED_ATTACHMENT_BYTES,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Channel and draft incarnation within one registered attachment's Chat.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct DraftTarget {
    pub(super) channel: ChannelId,
    id: uuid::Uuid,
    caret: usize,
}

struct Flight {
    cancel: CancellationToken,
    done: AtomicU64,
    total: u64,
    // Cancel and post admission are mutually exclusive. The exact request survives a lost receipt.
    posting: AtomicBool,
    post: Mutex<Option<ChannelRequest>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadProgress {
    Transferring { done: u64, total: u64 },
    Canceling,
    Posting,
}

pub(super) struct UploadFlight {
    flight: Arc<Flight>,
}

impl Drop for UploadFlight {
    fn drop(&mut self) {
        self.flight.cancel.cancel();
    }
}

pub(in crate::app) struct UploadJob {
    channel: ChannelId,
    files: Vec<DraftAttachment>,
    request: ChannelRequest,
    include_spans: bool,
    flight: Arc<Flight>,
}

impl UploadFlight {
    pub(super) fn start(
        channel: ChannelId,
        files: &[DraftAttachment],
        request: ChannelRequest,
        include_spans: bool,
    ) -> (Self, UploadJob) {
        let flight = Arc::new(Flight {
            cancel: CancellationToken::new(),
            done: 0.into(),
            total: files.iter().map(|attachment| attachment.file.size()).sum(),
            post: Mutex::new(None),
            posting: AtomicBool::new(false),
        });
        (
            Self {
                flight: flight.clone(),
            },
            UploadJob {
                channel,
                files: files.to_vec(),
                request,
                include_spans,
                flight,
            },
        )
    }

    fn progress(&self) -> UploadProgress {
        if self.flight.posting.load(Ordering::Relaxed) {
            UploadProgress::Posting
        } else if self.cancel_requested() {
            UploadProgress::Canceling
        } else {
            UploadProgress::Transferring {
                done: self.flight.done.load(Ordering::Relaxed),
                total: self.flight.total,
            }
        }
    }
    pub(super) fn cancel_requested(&self) -> bool {
        self.flight.cancel.is_cancelled()
    }

    pub(super) fn take_post(&self) -> Option<ChannelRequest> {
        self.flight.post.lock().unwrap().take()
    }
}

impl UploadJob {
    pub(super) fn prepare_post(
        self,
        endpoint: &Endpoint,
        wake: impl Fn(),
    ) -> Result<ChannelRequest> {
        let client = TransferClient::User(endpoint);
        self.prepare_post_with(wake, |file, channel, cancel, progress| {
            file.upload(&client, channel, cancel, progress)
        })
    }

    pub(super) fn prepare_post_with(
        mut self,
        wake: impl Fn(),
        mut upload: impl FnMut(
            &DraftFile,
            &ChannelId,
            &CancellationToken,
            &mut dyn FnMut(u64),
        ) -> Result<AttachmentId>,
    ) -> Result<ChannelRequest> {
        let post = match &mut self.request {
            ChannelRequest::PostUser { post, .. }
            | ChannelRequest::PostUserWithCoordinator { post, .. } => post,
            _ => anyhow::bail!("attachments require a user post"),
        };
        post.attachments.reserve(self.files.len());
        let mut completed = 0;
        let mut published = Instant::now();
        for DraftAttachment { bytes, file } in self.files {
            ensure!(!self.flight.cancel.is_cancelled(), "upload canceled");
            let id = upload(&file, &self.channel, &self.flight.cancel, &mut |bytes| {
                if published.elapsed() >= Duration::from_millis(100) {
                    self.flight
                        .done
                        .store(completed + bytes.min(file.size()), Ordering::Relaxed);
                    wake();
                    published = Instant::now();
                }
            })
            .with_context(|| format!("{}: upload failed", file.name()))?;
            completed += file.size();
            self.flight.done.store(completed, Ordering::Relaxed);
            if self.include_spans {
                post.attachment_spans
                    .push(bkpr_protocol::channels::ChannelAttachmentSpan {
                        start: bytes.start as u32,
                        end: bytes.end as u32,
                        attachment_id: id.clone(),
                    });
            }
            post.attachments.push(id);
        }
        post.attachment_spans
            .sort_unstable_by_key(|span| span.start);
        let mut exact = self.flight.post.lock().unwrap();
        ensure!(
            !self.flight.cancel.is_cancelled(),
            "upload canceled before posting"
        );
        *exact = Some(self.request.clone());
        self.flight.posting.store(true, Ordering::Relaxed);
        drop(exact);
        wake();
        Ok(self.request)
    }
}

impl Chat {
    pub(in crate::app) fn can_target_draft(&self, read_only: bool) -> bool {
        self.is_attending()
            && !self.picker_open()
            && self.writable(read_only)
            && self
                .active
                .as_ref()
                .is_some_and(|active| !self.sends.contains_key(&active.id))
    }

    pub(in crate::app) fn is_current_draft_target(
        &self,
        target: &DraftTarget,
        read_only: bool,
    ) -> bool {
        self.can_target_draft(read_only)
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.id == target.channel)
            && self
                .drafts
                .get(&target.channel)
                .is_some_and(|draft| draft.id == target.id)
    }

    pub(in crate::app) fn draft_target(&mut self, read_only: bool) -> Option<DraftTarget> {
        if !self.can_target_draft(read_only) {
            return None;
        }
        let channel = &self.active.as_ref()?.id;
        let draft = self.drafts.entry(channel.clone()).or_default();
        Some(DraftTarget {
            channel: channel.clone(),
            id: draft.id,
            caret: draft.input.cursor,
        })
    }

    pub(super) fn matching_draft(&mut self, target: &DraftTarget) -> Option<&mut Draft> {
        if self.sends.contains_key(&target.channel)
            || !self
                .catalog
                .get(&target.channel)
                .is_some_and(Self::can_write)
        {
            return None;
        }
        self.drafts
            .get_mut(&target.channel)
            .filter(|draft| draft.id == target.id)
    }

    /// Whether this exact writable draft has another attachment slot.
    pub(in crate::app) fn draft_has_file_slot(&mut self, target: &DraftTarget) -> bool {
        self.matching_draft(target)
            .is_some_and(|draft| draft.files.len() < MAX_ATTACHMENTS)
    }

    pub(in crate::app) fn begin_stage(&mut self, target: &DraftTarget) -> bool {
        let started = self.matching_draft(target).is_some_and(|draft| {
            if draft.staging.is_some() {
                false
            } else {
                draft.staging = Some(target.caret);
                true
            }
        });
        if started {
            self.redraw_target(target);
        }
        started
    }

    pub(in crate::app) fn end_stage(&mut self, target: &DraftTarget) {
        if let Some(draft) = self
            .drafts
            .get_mut(&target.channel)
            .filter(|draft| draft.id == target.id)
            && draft.staging.take().is_some()
        {
            self.redraw_target(target);
        }
    }

    fn redraw_target(&mut self, target: &DraftTarget) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.id == target.channel)
        {
            self.redraw();
        }
    }

    pub(in crate::app) fn stage_files(
        &mut self,
        target: &DraftTarget,
        files: Vec<DraftFile>,
    ) -> Result<(), &'static str> {
        let draft = self
            .matching_draft(target)
            .ok_or("Attachment draft is no longer writable")?;
        if files.len() > MAX_ATTACHMENTS - draft.files.len() {
            return Err("Too many attachments in this draft");
        }
        if draft
            .files
            .iter()
            .map(|attachment| &attachment.file)
            .chain(&files)
            .map(DraftFile::size)
            .sum::<u64>()
            > MAX_UNPOSTED_ATTACHMENT_BYTES
        {
            return Err("Choose attachments totaling at most 4 GiB per draft");
        }
        let at = draft.staging.unwrap_or(target.caret);
        draft.insert_attachments(at, files)?;
        self.redraw_target(target);
        Ok(())
    }

    pub(in crate::app) fn draft_failure(&mut self, target: &DraftTarget, message: String) {
        if let Some(draft) = self.matching_draft(target) {
            draft.error = Some(message);
            self.redraw_target(target);
        }
    }

    pub(in crate::app) fn paste_target_text(&mut self, target: &DraftTarget, text: &str) -> bool {
        let Some(draft) = self.matching_draft(target) else {
            return false;
        };
        draft.paste(text);
        self.redraw_target(target);
        true
    }

    pub(super) fn upload_progress(&self) -> Option<UploadProgress> {
        match self
            .active
            .as_ref()
            .and_then(|active| self.sends.get(&active.id))
        {
            Some(Send::Uploading(upload)) => Some(upload.progress()),
            _ => None,
        }
    }

    pub(super) fn can_cancel_upload(
        &self,
        read_only: bool,
        progress: Option<UploadProgress>,
    ) -> bool {
        !read_only
            && self.is_attending()
            && !self.picker_open()
            && matches!(progress, Some(UploadProgress::Transferring { .. }))
    }

    pub(super) fn cancel_upload(&mut self) -> bool {
        if let Some(Send::Uploading(upload)) = self
            .active
            .as_ref()
            .and_then(|active| self.sends.get(&active.id))
        {
            let exact = upload.flight.post.lock().unwrap();
            if exact.is_none() {
                upload.flight.cancel.cancel();
                return true;
            }
        }
        false
    }
}
