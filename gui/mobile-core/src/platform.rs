//! Services a front end's host platform provides to the shared client code.

use anyhow::Result;
use bkpr_foreground_transport::{
    ClipboardOperation, ClipboardRequest, ClipboardResponse, ClipboardResult, ConsentAccess,
    DownloadedAttachment,
};
use std::sync::Arc;

/// Native clipboard I/O performed off the UI thread after explicit user consent.
pub trait ClipboardPlatform: Send + Sync + 'static {
    /// Execute once, preserving exact MIME bytes. Check `access` immediately before OS I/O
    /// and discard reads after revocation. Return Unsupported for unavailable namespaces or
    /// representations; never coerce a URI, normalize text, or fabricate an empty clipboard.
    /// An error may follow an OS side effect and must never cause automatic replay.
    fn perform(
        &self,
        request: &ClipboardRequest,
        access: &ConsentAccess,
    ) -> Result<ClipboardResponse>;
}

/// Lifecycle of one explicit attachment download before platform handoff.
///
/// `started` runs on the UI thread. `progress` and `ended` may
/// run on a download or UI thread, so implementations must be cheap,
/// thread-safe and must not call back into the client.
pub trait AttachmentExportObserver: Send + Sync {
    /// One verified download started with its display name.
    fn started(&self, transfer: u64, name: &str);
    /// Cumulative bytes written to the private download file and its exact total.
    fn progress(&self, transfer: u64, copied: u64, total: u64);
    /// The transfer ended without platform handoff because it failed or was cancelled.
    fn ended(&self, transfer: u64);
}

/// Hands verified downloads to the platform's own storage.
pub trait AttachmentExport: AttachmentExportObserver {
    /// Save a verified private file where the user keeps downloads. It may retain a duplicate
    /// of the handle for a platform worker, but must return without copying the contents.
    fn save(&self, transfer: u64, attachment: &DownloadedAttachment) -> Result<()>;
}

/// One download the observer was told about, reported as ended unless the platform took it.
pub struct ExportTransfer {
    id: u64,
    observer: Arc<dyn AttachmentExportObserver>,
    handed_off: bool,
}

impl ExportTransfer {
    /// Announce the download of `name` under `id`, which must be unique in the process.
    pub fn start(id: u64, name: &str, observer: Arc<dyn AttachmentExportObserver>) -> Self {
        observer.started(id, name);
        Self {
            id,
            observer,
            handed_off: false,
        }
    }

    /// The transfer identity.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The platform now owns the transfer and reports its end.
    pub fn hand_off(mut self) {
        self.handed_off = true;
    }
}

impl Drop for ExportTransfer {
    fn drop(&mut self) {
        if !self.handed_off {
            self.observer.ended(self.id);
        }
    }
}

/// What the user is asked before a terminal application reaches the system clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardPrompt {
    /// Dialog title.
    pub heading: &'static str,
    /// Consequence of approving.
    pub message: &'static str,
    /// Label of the approving action.
    pub affirm: &'static str,
}

/// Title of a dialog that reports how a clipboard request ended.
pub const CLIPBOARD_NOTICE: &str = "Clipboard access";
/// A second approval while the system still serves an earlier one.
pub const CLIPBOARD_BUSY: &str =
    "Clipboard is still finishing an earlier operation. You can deny this request.";
/// An approved request passed its deadline.
pub const CLIPBOARD_TIMED_OUT: &str =
    "Clipboard access timed out. Its outcome may be unknown; nothing was retried.";
/// An approved request lost its pane or the foreground.
pub const CLIPBOARD_INTERRUPTED: &str =
    "Clipboard access was interrupted; its outcome may be unknown. Nothing was retried.";

/// The consent to ask for `operation`.
pub fn clipboard_prompt(operation: &ClipboardOperation) -> ClipboardPrompt {
    match operation {
        ClipboardOperation::Read { .. } => ClipboardPrompt {
            heading: "Share clipboard with this terminal?",
            message: "The application running in this pane wants to read your system clipboard. Only approve if you trust this application.",
            affirm: "Share clipboard",
        },
        ClipboardOperation::Write { .. } => ClipboardPrompt {
            heading: "Replace system clipboard?",
            message: "The application running in this pane wants to replace your system clipboard. Existing clipboard contents will be replaced.",
            affirm: "Copy to clipboard",
        },
    }
}

/// The response to send for an approved platform operation, and what to tell the user about it.
pub fn clipboard_outcome(result: Result<ClipboardResponse>) -> (ClipboardResponse, Option<String>) {
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            return (
                ClipboardResponse {
                    result: ClipboardResult::IoError,
                    contents: Vec::new(),
                    available: Vec::new(),
                    remember: false,
                },
                Some(format!(
                    "Clipboard operation failed: {error:#}. Nothing was retried."
                )),
            );
        }
    };
    let notice = match response.result {
        ClipboardResult::Success => None,
        ClipboardResult::Denied => Some("System clipboard access was denied."),
        ClipboardResult::Unsupported => Some(
            "This clipboard selection or format is not supported. No contents were substituted.",
        ),
        ClipboardResult::Busy => Some("The system clipboard is busy. Nothing was retried."),
        ClipboardResult::InvalidData => Some(
            "Clipboard data was invalid or exceeded the transfer limit. No contents were substituted.",
        ),
        ClipboardResult::IoError => Some("System clipboard access failed. Nothing was retried."),
    };
    (response, notice.map(str::to_owned))
}

/// What to tell the user when the backend did not confirm a response.
pub fn clipboard_unconfirmed(error: &anyhow::Error) -> String {
    format!("Clipboard response unconfirmed: {error:#}. Nothing was retried.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    impl AttachmentExportObserver for Log {
        fn started(&self, transfer: u64, name: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("started:{transfer}:{name}"));
        }
        fn progress(&self, _: u64, _: u64, _: u64) {}
        fn ended(&self, transfer: u64) {
            self.0.lock().unwrap().push(format!("ended:{transfer}"));
        }
    }

    #[test]
    fn a_transfer_ends_unless_the_platform_took_it() {
        let log = Arc::new(Log::default());
        drop(ExportTransfer::start(7, "a.txt", log.clone()));
        ExportTransfer::start(8, "b.txt", log.clone()).hand_off();
        assert_eq!(
            *log.0.lock().unwrap(),
            ["started:7:a.txt", "ended:7", "started:8:b.txt"]
        );
    }

    #[test]
    fn a_failed_operation_never_reports_contents() {
        let (response, notice) = clipboard_outcome(Err(anyhow::anyhow!("no focus")));
        assert_eq!(response.result, ClipboardResult::IoError);
        assert!(response.contents.is_empty() && response.available.is_empty());
        assert!(notice.unwrap().contains("no focus"));
    }
}
