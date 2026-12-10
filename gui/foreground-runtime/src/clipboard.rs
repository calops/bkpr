use anyhow::Result;
use bkpr_foreground_transport::{ClipboardRequest, ClipboardResponse, ConsentAccess};

/// Native clipboard I/O performed off the event thread after explicit user consent.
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
