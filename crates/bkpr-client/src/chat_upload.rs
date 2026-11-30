use super::{Chat, Draft, Send};
use crate::{app::composer_files::DraftFile, channel_files::TransferClient, transport::Endpoint};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{ChannelId, ChannelRequest, MAX_ATTACHMENTS};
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
}

struct Flight {
    cancel: CancellationToken,
    done: AtomicU64,
    total: u64,
    // Cancel and post admission are mutually exclusive. The exact request survives a lost receipt.
    posting: AtomicBool,
    post: Mutex<Option<ChannelRequest>>,
}

pub(super) struct UploadFlight {
    flight: Arc<Flight>,
    last_painted: (u64, bool),
}

impl Drop for UploadFlight {
    fn drop(&mut self) {
        self.flight.cancel.cancel();
    }
}

pub(in crate::app) struct UploadJob {
    channel: ChannelId,
    files: Vec<DraftFile>,
    request: ChannelRequest,
    flight: Arc<Flight>,
}

impl UploadFlight {
    pub(super) fn start(
        channel: ChannelId,
        files: &[DraftFile],
        request: ChannelRequest,
    ) -> (Self, UploadJob) {
        let flight = Arc::new(Flight {
            cancel: CancellationToken::new(),
            done: 0.into(),
            total: files.iter().map(DraftFile::size).sum(),
            post: Mutex::new(None),
            posting: AtomicBool::new(false),
        });
        (
            Self {
                flight: flight.clone(),
                last_painted: (0, false),
            },
            UploadJob {
                channel,
                files: files.to_vec(),
                request,
                flight,
            },
        )
    }

    pub(super) fn progress(&self) -> (u64, u64) {
        (self.flight.done.load(Ordering::Relaxed), self.flight.total)
    }

    pub(super) fn is_posting(&self) -> bool {
        self.flight.posting.load(Ordering::Relaxed)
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
        mut self,
        endpoint: &Endpoint,
        wake: impl Fn(),
    ) -> Result<ChannelRequest> {
        let post = match &mut self.request {
            ChannelRequest::PostUser { post, .. }
            | ChannelRequest::PostUserWithCoordinator { post, .. } => post,
            _ => anyhow::bail!("attachments require a user post"),
        };
        let client = TransferClient::User(endpoint);
        post.attachments.reserve(self.files.len());
        let mut completed = 0;
        let mut published = Instant::now();
        for file in self.files {
            ensure!(!self.flight.cancel.is_cancelled(), "upload canceled");
            let id = file
                .upload(&client, &self.channel, &self.flight.cancel, |bytes| {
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
            post.attachments.push(id);
        }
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
        let id = self.drafts.entry(channel.clone()).or_default().id;
        Some(DraftTarget {
            channel: channel.clone(),
            id,
        })
    }

    fn matching_draft(&mut self, target: &DraftTarget) -> Option<&mut Draft> {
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

    pub(in crate::app) fn begin_stage(&mut self, target: &DraftTarget) -> bool {
        let started = self
            .matching_draft(target)
            .is_some_and(|draft| !std::mem::replace(&mut draft.staging, true));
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
            && std::mem::take(&mut draft.staging)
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
        draft.files.extend(files);
        draft.completion = None;
        draft.error = None;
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

    pub(in crate::app) fn refresh_upload_progress(&mut self) {
        if let Some(Send::Uploading(upload)) = self
            .active
            .as_ref()
            .and_then(|active| self.sends.get_mut(&active.id))
        {
            let current = (upload.progress().0, upload.is_posting());
            if std::mem::replace(&mut upload.last_painted, current) != current {
                self.redraw();
            }
        }
    }

    pub(super) fn can_cancel_upload(&self) -> bool {
        self.active.as_ref().and_then(|active| self.sends.get(&active.id))
            .is_some_and(|send| matches!(send, Send::Uploading(upload) if !upload.is_posting() && !upload.cancel_requested()))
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
