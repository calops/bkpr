use super::{Page, PaneBrowser};
use crate::{ClipboardAccess, ClipboardPlatform, FiniteWork};
use anyhow::{Context, Result};
use bkpr_foreground_transport::{
    ClipboardDecision, ClipboardOperation, ClipboardPending, ClipboardReceiver, ClipboardResponse,
    ClipboardResult, ClipboardSender, clipboard_channel,
};
use slint::SharedString;
use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

struct Source {
    generation: u64,
    sender: ClipboardSender,
    foreground: Arc<AtomicBool>,
    context: SharedString,
}

#[derive(Default)]
pub(super) struct Clipboard {
    pub(super) platform: Option<Arc<dyn ClipboardPlatform>>,
    source: Option<Rc<Source>>,
    generation: u64,
    pending: Option<Arc<ClipboardPending>>,
    inflight: Option<Arc<ClipboardPending>>,
    answered: Option<String>,
    access: Option<ClipboardAccess>,
    notice: Option<String>,
    observer: Option<slint::JoinHandle<()>>,
    receipt: Option<slint::JoinHandle<()>>,
    worker: Option<FiniteWork>,
    worker_busy: Arc<AtomicBool>,
    deadline: slint::Timer,
}

struct BusyLease(Arc<AtomicBool>);
impl Drop for BusyLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Clipboard {
    pub(super) fn pause(&mut self) {
        if self.inflight.is_some() {
            self.notice = Some("Clipboard access was interrupted; its outcome may be unknown. Nothing was retried.".into());
        }
        self.finish();
    }

    fn finish(&mut self) {
        self.deadline.stop();
        if let Some(access) = self.access.take() {
            access.revoke();
        }
        if let Some(receipt) = self.receipt.take() {
            receipt.abort();
        }
        FiniteWork::cancel(&mut self.worker);
        self.inflight = None;
    }

    fn reset(&mut self) {
        self.finish();
        if let Some(observer) = self.observer.take() {
            observer.abort();
        }
        self.source = None;
        self.pending = None;
        self.answered = None;
        self.notice = None;
    }
}

impl PaneBrowser {
    /// Supply native clipboard I/O. No clipboard access or authority is acquired until a pane opens.
    pub fn configure_clipboard(&self, platform: impl ClipboardPlatform) {
        self.clipboard.borrow_mut().platform = Some(Arc::new(platform));
    }

    pub(super) fn prepare_clipboard(&self) -> Option<(ClipboardSender, ClipboardReceiver)> {
        self.clipboard.borrow_mut().reset();
        self.clipboard
            .borrow()
            .platform
            .as_ref()
            .map(|_| clipboard_channel())
    }

    pub(super) fn bind_clipboard(
        self: &Rc<Self>,
        sender: ClipboardSender,
        foreground: Arc<AtomicBool>,
        context: SharedString,
    ) -> Result<()> {
        let mut clipboard = self.clipboard.borrow_mut();
        clipboard.generation = clipboard.generation.wrapping_add(1);
        let source = Rc::new(Source {
            generation: clipboard.generation,
            sender,
            foreground,
            context,
        });
        let mut changes = source.sender.pending();
        clipboard.source = Some(source.clone());
        let weak = Rc::downgrade(self);
        clipboard.observer = Some(slint::spawn_local(async move {
            loop {
                let pending = changes.borrow_and_update().clone();
                let Some(owner) = weak.upgrade() else { return };
                if !owner.clipboard_source(&source) {
                    return;
                }
                {
                    let mut clipboard = owner.clipboard.borrow_mut();
                    if let Some(access) = &clipboard.access
                        && clipboard.inflight.as_ref().is_some_and(|active| {
                            pending
                                .as_ref()
                                .is_none_or(|pending| pending.request_id != active.request_id)
                        })
                    {
                        access.revoke();
                    }
                    clipboard.pending = pending;
                }
                owner.project_role_prompt();
                drop(owner);
                if changes.changed().await.is_err() {
                    if let Some(owner) = weak
                        .upgrade()
                        .filter(|owner| owner.clipboard_source(&source))
                    {
                        let mut clipboard = owner.clipboard.borrow_mut();
                        clipboard.pause();
                        clipboard.source = None;
                        clipboard.pending = None;
                        drop(clipboard);
                        owner.project_role_prompt();
                    }
                    return;
                }
            }
        })?);
        Ok(())
    }

    fn clipboard_source(&self, source: &Rc<Source>) -> bool {
        self.clipboard
            .borrow()
            .source
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, source))
    }

    fn clipboard_eligible(&self, source: &Rc<Source>) -> bool {
        self.clipboard_source(source)
            && self.page.get() == Page::Watching
            && !self.backgrounded.get()
            && self.terminal_foreground.get()
            && source.foreground.load(Ordering::Acquire)
    }

    pub(super) fn project_clipboard_prompt(&self) -> bool {
        if !self.terminal_foreground.get() || self.backgrounded.get() {
            return false;
        }
        let clipboard = self.clipboard.borrow();
        if let Some(notice) = &clipboard.notice {
            self.view.set_backend_prompt_key(slint::format!(
                "clipboard:notice:{}",
                clipboard.generation
            ));
            self.view
                .set_backend_prompt_heading("Clipboard access".into());
            self.view.set_backend_prompt_context("".into());
            self.view.set_backend_prompt_message(notice.as_str().into());
            self.view.set_backend_prompt_affirm("Close".into());
            self.view.set_backend_prompt_notice(true);
            self.view.set_backend_prompt_busy(false);
            self.view.set_backend_prompt_error("".into());
            self.view.set_backend_prompt_open(true);
            return true;
        }
        let Some(source) = clipboard
            .source
            .as_ref()
            .filter(|source| self.clipboard_eligible(source))
        else {
            return false;
        };
        let Some(pending) = clipboard.inflight.as_ref().or_else(|| {
            clipboard
                .pending
                .as_ref()
                .filter(|pending| clipboard.answered.as_ref() != Some(&pending.request_id))
        }) else {
            return false;
        };
        let (heading, message, affirmation) = match &pending.request.operation {
            ClipboardOperation::Read { .. } => (
                "Share clipboard with this terminal?",
                "The application running in this pane wants to read your system clipboard. Only approve if you trust this application.",
                "Share clipboard",
            ),
            ClipboardOperation::Write { .. } => (
                "Replace system clipboard?",
                "The application running in this pane wants to replace your system clipboard. Existing clipboard contents will be replaced.",
                "Copy to clipboard",
            ),
        };
        self.view.set_backend_prompt_key(slint::format!(
            "clipboard:{}:{}",
            source.generation,
            pending.request_id
        ));
        self.view.set_backend_prompt_heading(heading.into());
        self.view.set_backend_prompt_context(source.context.clone());
        self.view.set_backend_prompt_message(message.into());
        self.view.set_backend_prompt_affirm(affirmation.into());
        self.view.set_backend_prompt_notice(false);
        self.view
            .set_backend_prompt_busy(clipboard.inflight.is_some());
        self.view.set_backend_prompt_error("".into());
        self.view.set_backend_prompt_open(true);
        true
    }

    pub(super) fn decide_clipboard(self: &Rc<Self>, approve: bool) {
        if self.clipboard.borrow_mut().notice.take().is_some() {
            self.project_role_prompt();
            return;
        }
        let Some((source, pending)) = ({
            let clipboard = self.clipboard.borrow();
            if clipboard.inflight.is_some() {
                return;
            }
            clipboard
                .source
                .as_ref()
                .zip(clipboard.pending.as_ref())
                .map(|(source, pending)| (source.clone(), pending.clone()))
        }) else {
            return;
        };
        if !self.clipboard_eligible(&source) {
            return;
        }
        let mut clipboard = self.clipboard.borrow_mut();
        if clipboard.answered.as_ref() == Some(&pending.request_id) {
            return;
        }
        if approve && clipboard.worker_busy.swap(true, Ordering::AcqRel) {
            self.view.set_backend_prompt_error(
                "Clipboard is still finishing an earlier operation. You can deny this request."
                    .into(),
            );
            return;
        }
        clipboard.answered = Some(pending.request_id.clone());
        clipboard.inflight = Some(pending.clone());
        let weak = Rc::downgrade(self);
        let timed_source = source.clone();
        clipboard.deadline.start(slint::TimerMode::SingleShot, Duration::from_secs(10), move || {
            if let Some(owner) = weak.upgrade().filter(|owner| owner.clipboard_source(&timed_source)) {
                let mut clipboard = owner.clipboard.borrow_mut();
                clipboard.finish();
                clipboard.notice = Some("Clipboard access timed out. Its outcome may be unknown; nothing was retried.".into());
                drop(clipboard);
                owner.project_role_prompt();
            }
        });
        let access = ClipboardAccess::new(source.foreground.clone());
        clipboard.access = Some(access.clone());
        if !approve {
            drop(clipboard);
            self.send_clipboard(source, pending, ClipboardResponse::denied(), None);
            return;
        }
        let platform = clipboard
            .platform
            .clone()
            .expect("clipboard source has a platform");
        let lease = BusyLease(clipboard.worker_busy.clone());
        let request = pending.clone();
        let weak = Rc::downgrade(self);
        let result = FiniteWork::start(
            &mut clipboard.worker,
            move || async move {
                let _lease = lease;
                anyhow::ensure!(
                    access.is_current(),
                    "clipboard access revoked before OS operation"
                );
                let result = platform.perform(&request.request, &access);
                anyhow::ensure!(
                    access.is_current(),
                    "clipboard access revoked during OS operation"
                );
                result
            },
            move |result| {
                let Some(owner) = weak
                    .upgrade()
                    .filter(|owner| owner.clipboard_eligible(&source))
                else {
                    return;
                };
                let (response, notice) = match result {
                    Ok(response) => {
                        let notice = match response.result {
                        ClipboardResult::Success => None,
                        ClipboardResult::Denied => Some("System clipboard access was denied.".into()),
                        ClipboardResult::Unsupported => Some("This clipboard selection or format is not supported. No contents were substituted.".into()),
                        ClipboardResult::Busy => Some("The system clipboard is busy. Nothing was retried.".into()),
                        ClipboardResult::InvalidData => Some("Clipboard data was invalid or exceeded the transfer limit. No contents were substituted.".into()),
                        ClipboardResult::IoError => Some("System clipboard access failed. Nothing was retried.".into()),
                    };
                        (response, notice)
                    }
                    Err(error) => (
                        ClipboardResponse {
                            result: ClipboardResult::IoError,
                            contents: Vec::new(),
                            available: Vec::new(),
                            remember: false,
                        },
                        Some(format!(
                            "Clipboard operation failed: {error:#}. Nothing was retried."
                        )),
                    ),
                };
                owner.send_clipboard(source, pending, response, notice);
            },
        );
        if let Err(error) = result {
            clipboard.finish();
            clipboard.notice = Some(format!("Clipboard access unavailable: {error:#}"));
        }
        drop(clipboard);
        self.project_role_prompt();
    }

    fn send_clipboard(
        self: &Rc<Self>,
        source: Rc<Source>,
        pending: Arc<ClipboardPending>,
        response: ClipboardResponse,
        notice: Option<String>,
    ) {
        if !self.clipboard_eligible(&source) {
            return;
        }
        let Some(access) = self.clipboard.borrow().access.clone() else {
            return;
        };
        let (receipt, result) = oneshot::channel();
        if let Err(error) = source.sender.try_send(ClipboardDecision {
            pending,
            access,
            response,
            receipt,
        }) {
            let mut clipboard = self.clipboard.borrow_mut();
            clipboard.finish();
            clipboard.notice = Some(format!("Clipboard response was not sent: {error:#}"));
            drop(clipboard);
            self.project_role_prompt();
            return;
        }
        let weak = Rc::downgrade(self);
        let task = slint::spawn_local(async move {
            let result = result
                .await
                .context("clipboard response outcome unconfirmed")
                .and_then(|result| result);
            let Some(owner) = weak
                .upgrade()
                .filter(|owner| owner.clipboard_source(&source))
            else {
                return;
            };
            let mut clipboard = owner.clipboard.borrow_mut();
            clipboard.finish();
            clipboard.notice = match result {
                Ok(()) => notice,
                Err(error) => Some(format!(
                    "Clipboard response unconfirmed: {error:#}. Nothing was retried."
                )),
            };
            drop(clipboard);
            owner.project_role_prompt();
        });
        let mut clipboard = self.clipboard.borrow_mut();
        match task {
            Ok(task) => clipboard.receipt = Some(task),
            Err(error) => {
                clipboard.finish();
                clipboard.notice =
                    Some(format!("Clipboard response outcome unconfirmed: {error:#}"));
            }
        }
        drop(clipboard);
        self.project_role_prompt();
    }
}
