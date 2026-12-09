use super::{Holder, Principal};
use crate::{
    control_lease::{ControlLease, ProcessLifetime},
    harness::Peer,
    registry::{Registry, sessions::ClientLease},
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    AgentBindingGuard, ClientAuthority, Operation,
    display::{DisplayAction, DisplayAgent, DisplayRequest},
};
use std::{os::unix::net::UnixStream, sync::Arc};

pub(crate) enum Caller {
    Attachment(Arc<ClientLease>),
    Agent {
        agent: DisplayAgent,
        workspace: String,
        control: ControlLease,
        peer: ProcessLifetime,
    },
}

impl Caller {
    pub(crate) fn check_workspace(&self, workspace_id: &str) -> Result<()> {
        if let Self::Agent { workspace, .. } = self {
            ensure!(
                workspace == workspace_id,
                "display source is outside the agent's workspace"
            );
        }
        Ok(())
    }

    pub(super) fn principal(&self) -> Result<Principal<'_>> {
        let principal = match self {
            Self::Attachment(attachment) => Principal::Attachment(attachment),
            Self::Agent {
                agent,
                control,
                peer,
                ..
            } => {
                ensure!(peer.is_alive(), "display caller process exited");
                Principal::Agent {
                    launch_id: &agent.launch_id,
                    binding_generation: agent.binding_generation,
                    lease: control,
                }
            }
        };
        principal.ensure_live()?;
        Ok(principal)
    }
}

fn check_target(registry: &Registry, request: &DisplayRequest) -> Result<()> {
    request.validate()?;
    ensure!(
        request.target.session_instance_id == registry.session_info().session_instance_id,
        "display target belongs to another session runtime"
    );
    Ok(())
}

impl Registry {
    pub(crate) fn display_attachment(
        &self,
        authority: &ClientAuthority,
        request: DisplayRequest,
        stream: &UnixStream,
    ) -> Result<(Caller, DisplayRequest)> {
        check_target(self, &request)?;
        let op = Operation::Display { request };
        let attachment = self.client_lease(authority, &op, stream)?;
        attachment.owner().ensure_external_to_daemon()?;
        let caller = Caller::Attachment(attachment);
        caller.principal()?;
        let Operation::Display { request } = op else {
            unreachable!()
        };
        Ok((caller, request))
    }

    pub(crate) fn display_agent(
        &self,
        launch_id: &str,
        token: &str,
        guard: Option<AgentBindingGuard>,
        peer: &Peer,
        request: &DisplayRequest,
    ) -> Result<Caller> {
        check_target(self, request)?;
        ensure!(
            guard.is_some(),
            "display access requires an exact native binding guard"
        );
        ensure!(
            matches!(
                request.action,
                DisplayAction::Open {}
                    | DisplayAction::Inspect {}
                    | DisplayAction::Input { .. }
                    | DisplayAction::Release { .. }
            ),
            "display control decisions require a registered user attachment"
        );
        let mut launch = self.lookup_agent_callback(launch_id, token, guard)?;
        let process = self.admit_agent_callback(&mut launch, peer)?;
        ensure!(
            launch.managed.conversation.is_some(),
            "display access requires a live native binding"
        );
        let peer = ProcessLifetime::observe(&process)?;
        let workspace = self.channel_caller_workspace(&launch)?;
        let control = launch.control_lease()?;
        let caller = Caller::Agent {
            agent: DisplayAgent {
                launch_id: launch.grant.launch_id,
                binding_generation: launch.binding_generation,
            },
            workspace,
            control,
            peer,
        };
        caller.principal()?;
        Ok(caller)
    }

    pub(super) fn display_grant_recipient(
        &self,
        workspace: &str,
        agent: DisplayAgent,
    ) -> Result<Holder> {
        let launch = {
            let captures = self.inner.captures.lock().unwrap();
            let launch = captures
                .launches
                .get(&agent.launch_id)
                .context("display grant recipient ended")?;
            ensure!(
                launch.managed.conversation.is_some()
                    && launch.binding_generation == agent.binding_generation,
                "display grant recipient binding changed"
            );
            launch.clone()
        };
        ensure!(
            self.channel_caller_workspace(&launch)? == workspace,
            "display grant recipient belongs to another workspace"
        );
        let lease = launch.control_lease()?;
        Ok(Holder::Agent { agent, lease })
    }
}
