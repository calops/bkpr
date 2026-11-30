//! Reuses authenticated native channel principals for one bulk transfer.

use super::*;
use crate::{
    channels::{ChannelAccessLost, FileAccess, FileUpload, FileUploadStart, FileUploadStatus},
    control_lease::ProcessLifetime,
    harness::{Launch, Peer},
};
use bkpr_protocol::channels::{AttachmentDescriptor, AttachmentFileSpec, AttachmentId, ChannelId};

/// Registry admission for a single authenticated channel file request.
pub(crate) struct FileChannel<'a> {
    registry: &'a Registry,
    caller: Option<&'a Launch>,
    token: &'a str,
    access: FileAccess<'a>,
}

impl FileChannel<'_> {
    /// Checks the socket, peer process, retained lease and session lifetime.
    pub(crate) fn connected(&self) -> bool {
        !(self.access.cancelled)()
    }

    /// Checks the retained process and binding, workspace, socket and session lifetime.
    pub(crate) fn live(&self) -> bool {
        self.connected()
            && self.caller.is_none_or(|launch| {
                self.access
                    .workspace
                    .is_some_and(|workspace| self.registry.file_agent_live(launch, workspace))
            })
    }

    /// Starts or retrieves the authenticated principal's upload receipt.
    pub(crate) fn begin(
        &self,
        channel: &ChannelId,
        key: &str,
        spec: AttachmentFileSpec,
    ) -> Result<FileUploadStart> {
        ensure!(
            !key.contains(self.token)
                && !spec.display_name.contains(self.token)
                && !spec.mime_type.contains(self.token)
                && spec
                    .alt_text
                    .as_ref()
                    .is_none_or(|text| !text.contains(self.token)),
            "channel attachment metadata contains a private capability"
        );
        self.registry
            .inner
            .channels
            .begin_file(&self.access, channel, key, spec)
    }

    /// Looks up only this principal's upload key in the named channel.
    pub(crate) fn status(&self, channel: &ChannelId, key: &str) -> Result<FileUploadStatus> {
        self.registry
            .inner
            .channels
            .file_status(&self.access, channel, key)
    }

    /// Commits an upload only while the original authority and session remain live.
    pub(crate) fn finish(&self, upload: FileUpload, sha256: &str) -> Result<AttachmentDescriptor> {
        ensure!(self.live(), ChannelAccessLost);
        self.registry
            .inner
            .channels
            .finish_file(&self.access, upload, sha256)
    }

    /// Resolves the ordinary channel read ACL and opens the checked private file.
    pub(crate) fn open_file(
        &self,
        channel_id: &ChannelId,
        attachment_id: &AttachmentId,
    ) -> Result<(AttachmentDescriptor, File)> {
        self.registry
            .inner
            .channels
            .open_file(&self.access, channel_id, attachment_id)
    }

    /// Rechecks the original channel's read ACL without opening or resolving the file again.
    pub(crate) fn check_read(&self, channel_id: &ChannelId) -> Result<()> {
        self.registry
            .inner
            .channels
            .check_file_read(&self.access, channel_id)
    }
}

impl Registry {
    /// Runs an authorized managed-client file request for the life of both sockets.
    pub(crate) fn with_file_client<T>(
        &self,
        client: &sessions::ClientLease,
        endpoint_live: &dyn Fn() -> bool,
        action: impl FnOnce(&FileChannel<'_>) -> Result<T>,
    ) -> Result<T> {
        let connected = || client.channel_connected(endpoint_live);
        self.with_file_channel(
            &self.inner.session.session_id,
            client.channel_token(),
            None,
            None,
            &connected,
            action,
        )
    }

    /// Authenticates an exact launch and binding before running a file request.
    pub(crate) fn with_file_agent<T>(
        &self,
        origin: FileAgent<'_>,
        endpoint_live: &dyn Fn() -> bool,
        action: impl FnOnce(&FileChannel<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut launch =
            self.lookup_agent_callback(origin.launch_id, origin.token, origin.guard)?;
        let process = self.admit_agent_callback(&mut launch, origin.peer)?;
        let lifetime = ProcessLifetime::observe(&process)?;
        let workspace = self.channel_caller_workspace(&launch)?;
        let principal =
            crate::channels::agent_mention_id(&launch.grant.launch_id, launch.binding_generation);
        let connected = || endpoint_live() && lifetime.is_alive() && launch.channel_launch_alive();
        self.with_file_channel(
            &principal,
            &launch.grant.token,
            Some(&launch),
            Some(&workspace),
            &connected,
            action,
        )
    }

    fn with_file_channel<T>(
        &self,
        principal: &str,
        token: &str,
        caller: Option<&Launch>,
        workspace: Option<&str>,
        connected: &dyn Fn() -> bool,
        action: impl FnOnce(&FileChannel<'_>) -> Result<T>,
    ) -> Result<T> {
        let cancelled = || !connected() || self.session_end_requested();
        let admit = |workspace_id: &str| {
            ensure!(
                workspace.is_none_or(|own| own == workspace_id),
                ChannelAccessLost
            );
            self.channel_authority(workspace_id, caller, false, connected)
        };
        let channel = FileChannel {
            registry: self,
            caller,
            token,
            access: FileAccess {
                principal,
                workspace,
                admit: &admit,
                cancelled: &cancelled,
            },
        };
        ensure!(channel.live(), ChannelAccessLost);
        action(&channel)
    }
}

/// Credentials and the authenticated socket peer for the direct agent opener.
pub(crate) struct FileAgent<'a> {
    /// Exact launch identity supplied by the opener.
    pub(crate) launch_id: &'a str,
    /// Capture credential checked against the live launch.
    pub(crate) token: &'a str,
    /// Optional native conversation/binding witness supplied by the opener.
    pub(crate) guard: Option<AgentBindingGuard>,
    /// Socket-authenticated process validated against launch ancestry.
    pub(crate) peer: &'a Peer,
}
