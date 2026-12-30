use super::{Budget, generated::native_wire as g};
use crate::*;
use anyhow::{Context, Result, ensure};
use planus::{Builder, UnionOffset};

use super::agents::{read_agent_request, write_agent_request};
use super::pane::{read_pane_request, write_pane_request};
use super::paths::{path_bytes, read_path};
use super::types::*;

pub(super) fn write_operation(
    builder: &mut Builder,
    value: &Operation,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::Operation>> {
    budget.node(depth)?;
    Ok(match value {
        Operation::Usage {
            after,
            wait_ms,
            curated,
        } => {
            anyhow::ensure!(
                *wait_ms <= crate::usage::MAX_WAIT_MS,
                "usage wait exceeds limit"
            );
            let after = after
                .as_ref()
                .map(|cursor| {
                    let id = write_text(builder, &cursor.instance_id, budget)?;
                    Ok::<_, anyhow::Error>(g::UsageCursor::create(builder, id, cursor.revision))
                })
                .transpose()?;
            let offset = g::OperationUsage::create(builder, after, *wait_ms, *curated);
            g::Operation::create_operation_usage(builder, offset)
        }
        Operation::HarnessUsage {
            launch_id,
            token,
            report,
        } => {
            let launch = write_text(builder, launch_id, budget)?;
            let token = write_text(builder, token, budget)?;
            let report = super::usage::write_report(builder, report, budget, depth + 1)?;
            let offset = g::OperationHarnessUsage::create(builder, launch, token, report);
            g::Operation::create_operation_harness_usage(builder, offset)
        }
        Operation::DaemonInfo => {
            let offset = g::OperationDaemonInfo::create(builder);
            g::Operation::create_operation_daemon_info(builder, offset)
        }
        Operation::SessionOpen {
            name,
            defaults,
            initial,
        } => {
            let name = write_text(builder, name, budget)?;
            let defaults = defaults
                .as_ref()
                .map(|value| write_spawn_defaults(builder, value, budget, depth + 1))
                .transpose()?;
            let initial = initial
                .as_ref()
                .map(|value| write_pane_spawn_spec(builder, value, budget, depth + 1))
                .transpose()?;
            let offset = g::OperationSessionOpen::create(builder, name, defaults, initial);
            g::Operation::create_operation_session_open(builder, offset)
        }
        Operation::DaemonShutdown { daemon_id } => {
            let daemon_id = write_text(builder, daemon_id, budget)?;
            let offset = g::OperationDaemonShutdown::create(builder, daemon_id);
            g::Operation::create_operation_daemon_shutdown(builder, offset)
        }
        Operation::Notifications { request } => {
            let request = super::notifications::write_request(builder, request, budget, depth + 1)?;
            let offset = g::OperationNotifications::create(builder, request);
            g::Operation::create_operation_notifications(builder, offset)
        }
        Operation::Channels { request } => {
            let request = super::channels::write_request(builder, request, budget, depth + 1)?;
            let offset = g::OperationChannels::create(builder, request, true, true);
            g::Operation::create_operation_channels(builder, offset)
        }
        Operation::Roles { request } => {
            let request = super::roles::write_request(builder, request, budget, depth + 1)?;
            let offset = g::OperationRoles::create(builder, request);
            g::Operation::create_operation_roles(builder, offset)
        }
        Operation::GraphicalAttach { spec } => {
            let placement = write_graphical_placement(builder, &spec.placement, budget, depth + 1)?;
            let title = write_text(builder, &spec.title, budget)?;
            let socket = path_bytes(&spec.socket)?;
            budget.bytes(socket.len())?;
            let socket = builder.create_vector(socket.as_ref());
            let offset = g::OperationGraphicalAttach::create(builder, placement, title, socket);
            g::Operation::create_operation_graphical_attach(builder, offset)
        }
        Operation::GraphicalLaunch { spec } => {
            let placement = write_graphical_placement(builder, &spec.placement, budget, depth + 1)?;
            let title = write_text(builder, &spec.title, budget)?;
            let argv = write_argv(builder, &spec.argv, budget)?;
            let cwd = path_bytes(&spec.cwd)?;
            budget.bytes(cwd.len())?;
            let cwd = builder.create_vector(cwd.as_ref());
            let shell_command = spec
                .shell_command
                .as_deref()
                .map(|command| write_text(builder, command, budget))
                .transpose()?;
            let offset = g::OperationGraphicalLaunch::create(
                builder,
                placement,
                title,
                argv,
                cwd,
                spec.width,
                spec.height,
                shell_command,
            );
            g::Operation::create_operation_graphical_launch(builder, offset)
        }
        Operation::ChatOpen {
            workspace_id,
            placement,
        } => {
            let workspace = write_text(builder, workspace_id, budget)?;
            let (kind, window, revision, split) = match placement {
                ChatPlacement::Current => (g::ChatPlacementKind::Current, None, 0, None),
                ChatPlacement::Window => (g::ChatPlacementKind::Window, None, 0, None),
                ChatPlacement::Beside {
                    window_id,
                    expected_revision,
                    split,
                } => (
                    g::ChatPlacementKind::Beside,
                    Some(write_text(builder, window_id, budget)?),
                    *expected_revision,
                    Some(write_leaf_split(builder, split, budget, depth + 1)?),
                ),
            };
            let offset =
                g::OperationChatOpen::create(builder, workspace, kind, window, revision, split);
            g::Operation::create_operation_chat_open(builder, offset)
        }
        Operation::ManagedHarnesses => {
            let offset = g::OperationManagedHarnesses::create(builder);
            g::Operation::create_operation_managed_harnesses(builder, offset)
        }
        Operation::ManagedWindowCreate {
            workspace_id,
            expected_revision,
            kind,
            size,
        } => {
            let workspace_id = write_text(builder, workspace_id, budget)?;
            let size = write_size(builder, size, budget, depth + 1)?;
            let offset = g::OperationManagedWindowCreate::create(
                builder,
                workspace_id,
                *expected_revision,
                write_harness_kind(*kind),
                size,
            );
            g::Operation::create_operation_managed_window_create(builder, offset)
        }
        Operation::PaneGuiLaunch {
            placement,
            argv,
            cwd,
        } => {
            let placement = match placement {
                GuiPlacement::Replace => g::GuiPlacement::Replace,
                GuiPlacement::Right => g::GuiPlacement::Right,
                GuiPlacement::Down => g::GuiPlacement::Down,
                GuiPlacement::Window => g::GuiPlacement::Window,
            };
            let argv = write_argv(builder, argv, budget)?;
            let cwd = path_bytes(cwd)?;
            budget.bytes(cwd.len())?;
            let cwd = builder.create_vector(cwd.as_ref());
            let offset = g::OperationPaneGuiLaunch::create(builder, placement, argv, cwd);
            g::Operation::create_operation_pane_gui_launch(builder, offset)
        }
        Operation::Display { request } => {
            let offset = super::display::write_request(builder, request, budget, depth + 1)?;
            g::Operation::create_operation_display(builder, offset)
        }
        Operation::SessionInfo => {
            let offset = g::OperationSessionInfo::create(builder);
            g::Operation::create_operation_session_info(builder, offset)
        }
        Operation::ClientRegister {
            session_id,
            daemon_id,
            session_instance_id,
        } => {
            let session_id = {
                budget.bytes(session_id.len())?;
                builder.create_string(session_id.as_str())
            };
            let daemon_id = {
                budget.bytes(daemon_id.len())?;
                builder.create_string(daemon_id.as_str())
            };
            let session_instance_id = write_text(builder, session_instance_id, budget)?;
            let offset = g::OperationClientRegister::create(
                builder,
                session_id,
                daemon_id,
                session_instance_id,
            );
            g::Operation::create_operation_client_register(builder, offset)
        }
        Operation::Client { authority, request } => {
            let authority = write_client_authority(builder, authority, budget, depth + 1)?;
            let request = write_operation(builder, request, budget, depth + 1)?;
            let offset = g::OperationClient::create(builder, authority, request);
            g::Operation::create_operation_client(builder, offset)
        }
        Operation::ClientActivate {
            detach_others,
            agent_socket,
            widgets,
        } => {
            let detach_others = *detach_others;
            let agent_socket = agent_socket
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        let bytes = path_bytes(value)?;
                        budget.bytes(bytes.len())?;
                        builder.create_vector(bytes.as_ref())
                    })
                })
                .transpose()?;
            let offset =
                g::OperationClientActivate::create(builder, detach_others, agent_socket, *widgets);
            g::Operation::create_operation_client_activate(builder, offset)
        }
        Operation::ClientDetach => {
            let offset = g::OperationClientDetach::create(builder);
            g::Operation::create_operation_client_detach(builder, offset)
        }
        Operation::Inspect => {
            let offset = g::OperationInspect::create(builder);
            g::Operation::create_operation_inspect(builder, offset)
        }
        Operation::ControlInspect { query } => {
            budget.node(depth + 1)?;
            let workspace_id = write_optional_text(builder, query.workspace_id.as_deref(), budget)?;
            let window_id = write_optional_text(builder, query.window_id.as_deref(), budget)?;
            let pane_id = write_optional_text(builder, query.pane_id.as_deref(), budget)?;
            let after = write_optional_text(builder, query.after.as_deref(), budget)?;
            let limit = write_optional_usize(builder, query.limit, budget, depth + 2)?;
            let query = g::InspectQuery::create(
                builder,
                workspace_id,
                window_id,
                pane_id,
                query.detail,
                query.include_retired,
                after,
                limit,
            );
            let offset = g::OperationControlInspect::create(builder, query);
            g::Operation::create_operation_control_inspect(builder, offset)
        }
        Operation::ControlPaneRead { pane_id, query } => {
            budget.node(depth + 1)?;
            let pane_id = write_text(builder, pane_id, budget)?;
            let tail_rows = write_optional_usize(builder, query.tail_rows, budget, depth + 2)?;
            let offset = write_optional_usize(builder, query.offset, budget, depth + 2)?;
            let max_bytes = write_optional_usize(builder, query.max_bytes, budget, depth + 2)?;
            let expected_revision = query
                .expected_revision
                .map(|value| {
                    budget.node(depth + 2)?;
                    Ok::<_, anyhow::Error>(g::OptionalU64::create(builder, value))
                })
                .transpose()?;
            let query = g::TerminalReadQuery::create(
                builder,
                query.text,
                tail_rows,
                offset,
                max_bytes,
                expected_revision,
            );
            let offset = g::OperationControlPaneRead::create(builder, pane_id, query);
            g::Operation::create_operation_control_pane_read(builder, offset)
        }
        Operation::CiRefresh { target } => {
            let pane_id = write_ci_text(builder, budget, &target.pane_id)?;
            let cwd = path_bytes(&target.cwd)?;
            budget.bytes(cwd.len())?;
            let cwd = builder.create_vector(cwd.as_ref());
            let provider = match target.repository.provider {
                ForgeProvider::Github => g::ForgeProvider::Github,
            };
            let host = write_ci_text(builder, budget, &target.repository.host)?;
            let path = write_ci_text(builder, budget, &target.repository.path)?;
            let web_url = write_ci_text(builder, budget, &target.repository.web_url)?;
            let head_sha = write_ci_text(builder, budget, &target.head_sha)?;
            let local_head_sha = write_ci_text(builder, budget, &target.local_head_sha)?;
            let checked_ref = target
                .checked_ref
                .as_deref()
                .map(|text| write_ci_text(builder, budget, text))
                .transpose()?;
            let offset = g::OperationCiRefresh::create(
                builder,
                pane_id,
                cwd,
                provider,
                host,
                path,
                web_url,
                head_sha,
                local_head_sha,
                checked_ref,
            );
            g::Operation::create_operation_ci_refresh(builder, offset)
        }
        Operation::Context { pane_id } => {
            let pane_id = pane_id
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        budget.bytes(value.len())?;
                        builder.create_string(value.as_str())
                    })
                })
                .transpose()?;
            let offset = g::OperationContext::create(builder, pane_id);
            g::Operation::create_operation_context(builder, offset)
        }
        Operation::RecoveryList => {
            let offset = g::OperationRecoveryList::create(builder);
            g::Operation::create_operation_recovery_list(builder, offset)
        }
        Operation::PaneResume { pane_id, expected } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let expected = write_harness_recovery(builder, expected, budget, depth + 1)?;
            let offset = g::OperationPaneResume::create(builder, pane_id, expected);
            g::Operation::create_operation_pane_resume(builder, offset)
        }
        Operation::HarnessBegin { kind } => {
            let kind = write_harness_kind(*kind);
            let offset = g::OperationHarnessBegin::create(builder, kind);
            g::Operation::create_operation_harness_begin(builder, offset)
        }
        Operation::HarnessEvent {
            launch_id,
            token,
            event,
        } => {
            let launch_id = {
                budget.bytes(launch_id.len())?;
                builder.create_string(launch_id.as_str())
            };
            let token = {
                budget.bytes(token.len())?;
                builder.create_string(token.as_str())
            };
            let event = write_capture_event(builder, event, budget, depth + 1)?;
            let offset = g::OperationHarnessEvent::create(builder, launch_id, token, event);
            g::Operation::create_operation_harness_event(builder, offset)
        }
        Operation::HarnessContext { launch_id, token } => {
            let launch_id = {
                budget.bytes(launch_id.len())?;
                builder.create_string(launch_id.as_str())
            };
            let token = {
                budget.bytes(token.len())?;
                builder.create_string(token.as_str())
            };
            let offset = g::OperationHarnessContext::create(builder, launch_id, token);
            g::Operation::create_operation_harness_context(builder, offset)
        }
        Operation::Agent {
            launch_id,
            token,
            guard,
            request,
        } => {
            let launch_id = {
                budget.bytes(launch_id.len())?;
                builder.create_string(launch_id.as_str())
            };
            let token = {
                budget.bytes(token.len())?;
                builder.create_string(token.as_str())
            };
            let request = write_agent_request(builder, request, budget, depth + 1)?;
            let guard = guard
                .as_ref()
                .map(|guard| -> Result<_> {
                    budget.node(depth + 1)?;
                    let conversation =
                        write_native_conversation(builder, &guard.conversation, budget, depth + 2)?;
                    let context_id = write_text(builder, &guard.context_id, budget)?;
                    Ok(g::AgentBindingGuard::create(
                        builder,
                        conversation,
                        context_id,
                    ))
                })
                .transpose()?;
            let offset = g::OperationAgent::create(builder, launch_id, token, request, guard);
            g::Operation::create_operation_agent(builder, offset)
        }
        Operation::WorkspaceCreate { name, initial } => {
            let name = name
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        budget.bytes(value.len())?;
                        builder.create_string(value.as_str())
                    })
                })
                .transpose()?;
            let initial = initial
                .as_ref()
                .map(|value| write_pane_spawn_spec(builder, value, budget, depth + 1))
                .transpose()?;
            let offset = g::OperationWorkspaceCreate::create(builder, name, initial);
            g::Operation::create_operation_workspace_create(builder, offset)
        }
        Operation::WorkspaceRename {
            workspace_id,
            expected_revision,
            name,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let expected_revision = *expected_revision;
            let name = {
                budget.bytes(name.len())?;
                builder.create_string(name.as_str())
            };
            let offset =
                g::OperationWorkspaceRename::create(builder, workspace_id, expected_revision, name);
            g::Operation::create_operation_workspace_rename(builder, offset)
        }
        Operation::WorkspaceClose {
            workspace_id,
            expected_revision,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let expected_revision = *expected_revision;
            let offset =
                g::OperationWorkspaceClose::create(builder, workspace_id, expected_revision);
            g::Operation::create_operation_workspace_close(builder, offset)
        }
        Operation::WindowCreate {
            workspace_id,
            expected_revision,
            name,
            spec,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let expected_revision = *expected_revision;
            let name = name
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        budget.bytes(value.len())?;
                        builder.create_string(value.as_str())
                    })
                })
                .transpose()?;
            let spec = write_pane_spawn_spec(builder, spec, budget, depth + 1)?;
            let offset = g::OperationWindowCreate::create(
                builder,
                workspace_id,
                expected_revision,
                name,
                spec,
            );
            g::Operation::create_operation_window_create(builder, offset)
        }
        Operation::WindowRename {
            workspace_id,
            window_id,
            expected_revision,
            name,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let window_id = {
                budget.bytes(window_id.len())?;
                builder.create_string(window_id.as_str())
            };
            let expected_revision = *expected_revision;
            let name = {
                budget.bytes(name.len())?;
                builder.create_string(name.as_str())
            };
            let offset = g::OperationWindowRename::create(
                builder,
                workspace_id,
                window_id,
                expected_revision,
                name,
            );
            g::Operation::create_operation_window_rename(builder, offset)
        }
        Operation::WindowClose {
            workspace_id,
            window_id,
            expected_revision,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let window_id = {
                budget.bytes(window_id.len())?;
                builder.create_string(window_id.as_str())
            };
            let expected_revision = *expected_revision;
            let offset = g::OperationWindowClose::create(
                builder,
                workspace_id,
                window_id,
                expected_revision,
            );
            g::Operation::create_operation_window_close(builder, offset)
        }
        Operation::PaneSpawn {
            workspace_id,
            window_id,
            expected_revision,
            panes,
            layout,
        } => {
            let workspace_id = workspace_id
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        budget.bytes(value.len())?;
                        builder.create_string(value.as_str())
                    })
                })
                .transpose()?;
            let window_id = window_id
                .as_ref()
                .map(|value| -> Result<_> {
                    Ok({
                        budget.bytes(value.len())?;
                        builder.create_string(value.as_str())
                    })
                })
                .transpose()?;
            let expected_revision = expected_revision
                .as_ref()
                .map(|value| -> Result<_> {
                    let value = *value;
                    Ok(g::OptionalU64::create(builder, value))
                })
                .transpose()?;
            budget.vector(panes.len(), std::mem::size_of::<PaneSpawnEntry>())?;
            let mut entries = Vec::with_capacity(panes.len());
            for entry in panes {
                budget.node(depth + 1)?;
                budget.bytes(entry.reference.len())?;
                let reference = builder.create_string(&entry.reference);
                let spec = write_pane_spawn_spec(builder, &entry.spec, budget, depth + 2)?;
                entries.push(g::PaneSpawnEntry::create(builder, reference, spec));
            }
            let panes = builder.create_vector(&entries);
            let layout = layout
                .as_ref()
                .map(|layout| -> Result<_> {
                    budget.node(depth + 1)?;
                    let value = write_spawn_layout_node(builder, layout, budget, depth + 2)?;
                    Ok(g::OptionalSpawnLayout::create(builder, value))
                })
                .transpose()?;
            let offset = g::OperationPaneSpawn::create(
                builder,
                workspace_id,
                window_id,
                expected_revision,
                panes,
                layout,
            );
            g::Operation::create_operation_pane_spawn(builder, offset)
        }
        Operation::PaneReopen {
            workspace_id,
            window_id,
            expected_revision,
            pane_id,
            spec,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let window_id = {
                budget.bytes(window_id.len())?;
                builder.create_string(window_id.as_str())
            };
            let expected_revision = *expected_revision;
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let spec = write_pane_spawn_spec(builder, spec, budget, depth + 1)?;
            let offset = g::OperationPaneReopen::create(
                builder,
                workspace_id,
                window_id,
                expected_revision,
                pane_id,
                spec,
            );
            g::Operation::create_operation_pane_reopen(builder, offset)
        }
        Operation::PaneTerminate { pane_id } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let offset = g::OperationPaneTerminate::create(builder, pane_id);
            g::Operation::create_operation_pane_terminate(builder, offset)
        }
        Operation::PaneForget { pane_id } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let offset = g::OperationPaneForget::create(builder, pane_id);
            g::Operation::create_operation_pane_forget(builder, offset)
        }
        Operation::PaneRename { pane_id, title } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let title = {
                budget.bytes(title.len())?;
                builder.create_string(title.as_str())
            };
            let offset = g::OperationPaneRename::create(builder, pane_id, title);
            g::Operation::create_operation_pane_rename(builder, offset)
        }
        Operation::LayoutUpdate {
            workspace_id,
            window_id,
            expected_revision,
            layout,
        } => {
            let workspace_id = {
                budget.bytes(workspace_id.len())?;
                builder.create_string(workspace_id.as_str())
            };
            let window_id = {
                budget.bytes(window_id.len())?;
                builder.create_string(window_id.as_str())
            };
            let expected_revision = *expected_revision;
            let layout = layout
                .as_ref()
                .map(|value| -> Result<_> {
                    budget.node(depth + 1)?;
                    let value = write_layout_node(builder, value, budget, depth + 2)?;
                    Ok(g::OptionalLayout::create(builder, value))
                })
                .transpose()?;
            let offset = g::OperationLayoutUpdate::create(
                builder,
                workspace_id,
                window_id,
                expected_revision,
                layout,
            );
            g::Operation::create_operation_layout_update(builder, offset)
        }
        Operation::Pane { pane_id, request } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let request = write_pane_request(builder, request, budget, depth + 1)?;
            let offset = g::OperationPane::create(builder, pane_id, request);
            g::Operation::create_operation_pane(builder, offset)
        }
        Operation::Wait { after, wait_ms } => {
            let after = *after;
            let wait_ms = *wait_ms;
            let offset = g::OperationWait::create(builder, after, wait_ms);
            g::Operation::create_operation_wait(builder, offset)
        }
        Operation::Shutdown => {
            let offset = g::OperationShutdown::create(builder);
            g::Operation::create_operation_shutdown(builder, offset)
        }
    })
}

pub(super) fn read_operation(
    value: g::OperationRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Operation> {
    budget.node(depth)?;
    Ok(match value {
        g::OperationRef::OperationUsage(value) => {
            let wait_ms = value.wait_ms()?;
            anyhow::ensure!(
                wait_ms <= crate::usage::MAX_WAIT_MS,
                "usage wait exceeds limit"
            );
            let after = value
                .after()?
                .map(|cursor| {
                    Ok::<_, anyhow::Error>(crate::usage::UsageCursor {
                        instance_id: read_text(cursor.instance_id()?, budget)?,
                        revision: cursor.revision()?,
                    })
                })
                .transpose()?;
            Operation::Usage {
                after,
                wait_ms,
                curated: value.curated()?,
            }
        }
        g::OperationRef::OperationHarnessUsage(value) => Operation::HarnessUsage {
            launch_id: read_text(value.launch_id()?, budget)?,
            token: read_text(value.token()?, budget)?,
            report: super::usage::read_report(value.report()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationDaemonInfo(_) => Operation::DaemonInfo,
        g::OperationRef::OperationSessionOpen(value) => Operation::SessionOpen {
            name: read_text(value.name()?, budget)?,
            defaults: value
                .defaults()?
                .map(|value| read_spawn_defaults(value, budget, depth + 1).map(Box::new))
                .transpose()?,
            initial: value
                .initial()?
                .map(|value| read_pane_spawn_spec(value, budget, depth + 1))
                .transpose()?,
        },
        g::OperationRef::OperationDaemonShutdown(value) => Operation::DaemonShutdown {
            daemon_id: read_text(value.daemon_id()?, budget)?,
        },
        g::OperationRef::OperationNotifications(value) => Operation::Notifications {
            request: super::notifications::read_request(value.request()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationChannels(value) => Operation::Channels {
            request: super::channels::read_operation(value, budget, depth + 1)?,
        },
        g::OperationRef::OperationRoles(value) => Operation::Roles {
            request: super::roles::read_request(value.request()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationGraphicalAttach(value) => {
            let socket = value.socket()?;
            budget.bytes(socket.len())?;
            Operation::GraphicalAttach {
                spec: GraphicalAttachSpec {
                    placement: read_graphical_placement(value.placement()?, budget, depth + 1)?,
                    title: read_text(value.title()?, budget)?,
                    socket: read_path(socket)?,
                },
            }
        }
        g::OperationRef::OperationGraphicalLaunch(value) => {
            let cwd = value.cwd()?;
            budget.bytes(cwd.len())?;
            Operation::GraphicalLaunch {
                spec: GraphicalLaunchSpec {
                    placement: read_graphical_placement(value.placement()?, budget, depth + 1)?,
                    title: read_text(value.title()?, budget)?,
                    argv: read_argv(value.argv()?, budget)?,
                    cwd: read_path(cwd)?,
                    width: value.width()?,
                    height: value.height()?,
                    shell_command: value
                        .shell_command()?
                        .map(|command| read_text(command, budget))
                        .transpose()?,
                },
            }
        }
        g::OperationRef::OperationChatOpen(value) => Operation::ChatOpen {
            workspace_id: read_text(value.workspace_id()?, budget)?,
            placement: match value.placement()? {
                g::ChatPlacementKind::Current => ChatPlacement::Current,
                g::ChatPlacementKind::Window => ChatPlacement::Window,
                g::ChatPlacementKind::Beside => ChatPlacement::Beside {
                    window_id: read_text(
                        value
                            .window_id()?
                            .context("chat placement omits its window")?,
                        budget,
                    )?,
                    expected_revision: value.expected_revision()?,
                    split: read_leaf_split(
                        value.split()?.context("chat placement omits its split")?,
                        budget,
                        depth + 1,
                    )?,
                },
            },
        },
        g::OperationRef::OperationManagedHarnesses(_) => Operation::ManagedHarnesses,
        g::OperationRef::OperationManagedWindowCreate(value) => Operation::ManagedWindowCreate {
            workspace_id: read_text(value.workspace_id()?, budget)?,
            expected_revision: value.expected_revision()?,
            kind: read_harness_kind(value.kind()?.context("managed launch omits its harness")?),
            size: read_size(value.size()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationPaneGuiLaunch(value) => {
            let cwd = value.cwd()?;
            budget.bytes(cwd.len())?;
            Operation::PaneGuiLaunch {
                placement: match value.placement()? {
                    g::GuiPlacement::Replace => GuiPlacement::Replace,
                    g::GuiPlacement::Right => GuiPlacement::Right,
                    g::GuiPlacement::Down => GuiPlacement::Down,
                    g::GuiPlacement::Window => GuiPlacement::Window,
                },
                argv: read_argv(value.argv()?, budget)?,
                cwd: read_path(cwd)?,
            }
        }
        g::OperationRef::OperationDisplay(value) => Operation::Display {
            request: super::display::read_request(value, budget, depth + 1)?,
        },
        g::OperationRef::OperationSessionInfo(_value) => Operation::SessionInfo,
        g::OperationRef::OperationClientRegister(value) => Operation::ClientRegister {
            session_id: {
                let text = value.session_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            daemon_id: {
                let text = value.daemon_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            session_instance_id: read_text(value.session_instance_id()?, budget)?,
        },
        g::OperationRef::OperationClient(value) => Operation::Client {
            authority: read_client_authority(value.authority()?, budget, depth + 1)?,
            request: Box::new(read_operation(value.request()?, budget, depth + 1)?),
        },
        g::OperationRef::OperationClientActivate(value) => Operation::ClientActivate {
            detach_others: value.detach_others()?,
            agent_socket: value
                .agent_socket()?
                .map(|value| -> Result<_> {
                    Ok({
                        let bytes = value;
                        budget.bytes(bytes.len())?;
                        read_path(bytes)?
                    })
                })
                .transpose()?,
            widgets: value.widgets()?,
        },
        g::OperationRef::OperationClientDetach(_value) => Operation::ClientDetach,
        g::OperationRef::OperationInspect(_value) => Operation::Inspect,
        g::OperationRef::OperationControlInspect(value) => {
            budget.node(depth + 1)?;
            let query = value.query()?;
            Operation::ControlInspect {
                query: control::InspectQuery {
                    workspace_id: read_optional_text(query.workspace_id()?, budget)?,
                    window_id: read_optional_text(query.window_id()?, budget)?,
                    pane_id: read_optional_text(query.pane_id()?, budget)?,
                    detail: query.detail()?,
                    include_retired: query.include_retired()?,
                    after: read_optional_text(query.after()?, budget)?,
                    limit: read_optional_usize(query.limit()?, budget, depth + 2)?,
                },
            }
        }
        g::OperationRef::OperationControlPaneRead(value) => {
            budget.node(depth + 1)?;
            let query = value.query()?;
            Operation::ControlPaneRead {
                pane_id: read_text(value.pane_id()?, budget)?,
                query: control::TerminalReadQuery {
                    text: query.text()?,
                    tail_rows: read_optional_usize(query.tail_rows()?, budget, depth + 2)?,
                    offset: read_optional_usize(query.offset()?, budget, depth + 2)?,
                    max_bytes: read_optional_usize(query.max_bytes()?, budget, depth + 2)?,
                    expected_revision: query
                        .expected_revision()?
                        .map(|value| {
                            budget.node(depth + 2)?;
                            Ok::<_, anyhow::Error>(value.value()?)
                        })
                        .transpose()?,
                },
            }
        }
        g::OperationRef::OperationCiRefresh(value) => {
            let cwd = value.cwd()?;
            budget.bytes(cwd.len())?;
            Operation::CiRefresh {
                target: CiRefreshTarget {
                    pane_id: read_ci_text(value.pane_id()?, budget)?,
                    cwd: read_path(cwd)?,
                    repository: ForgeRepository {
                        provider: match value.provider()? {
                            g::ForgeProvider::Github => ForgeProvider::Github,
                        },
                        host: read_ci_text(value.host()?, budget)?,
                        path: read_ci_text(value.path()?, budget)?,
                        web_url: read_ci_text(value.web_url()?, budget)?,
                    },
                    head_sha: read_ci_text(value.head_sha()?, budget)?,
                    local_head_sha: read_ci_text(value.local_head_sha()?, budget)?,
                    checked_ref: value
                        .checked_ref()?
                        .map(|text| read_ci_text(text, budget))
                        .transpose()?,
                },
            }
        }
        g::OperationRef::OperationContext(value) => Operation::Context {
            pane_id: value
                .pane_id()?
                .map(|value| -> Result<_> {
                    Ok({
                        let text = value;
                        budget.bytes(text.len())?;
                        text.to_owned()
                    })
                })
                .transpose()?,
        },
        g::OperationRef::OperationRecoveryList(_value) => Operation::RecoveryList,
        g::OperationRef::OperationPaneResume(value) => Operation::PaneResume {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected: read_harness_recovery(value.expected()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationHarnessBegin(value) => Operation::HarnessBegin {
            kind: read_harness_kind(value.kind()?),
        },
        g::OperationRef::OperationHarnessEvent(value) => Operation::HarnessEvent {
            launch_id: {
                let text = value.launch_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            token: {
                let text = value.token()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            event: read_capture_event(value.event()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationHarnessContext(value) => Operation::HarnessContext {
            launch_id: {
                let text = value.launch_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            token: {
                let text = value.token()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationAgent(value) => Operation::Agent {
            launch_id: {
                let text = value.launch_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            token: {
                let text = value.token()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            guard: value
                .guard()?
                .map(|guard| -> Result<_> {
                    budget.node(depth + 1)?;
                    Ok(AgentBindingGuard {
                        conversation: read_native_conversation(
                            guard.conversation()?,
                            budget,
                            depth + 2,
                        )?,
                        context_id: read_text(guard.context_id()?, budget)?,
                    })
                })
                .transpose()?,
            request: read_agent_request(value.request()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationWorkspaceCreate(value) => Operation::WorkspaceCreate {
            name: value
                .name()?
                .map(|value| -> Result<_> {
                    Ok({
                        let text = value;
                        budget.bytes(text.len())?;
                        text.to_owned()
                    })
                })
                .transpose()?,
            initial: value
                .initial()?
                .map(|value| read_pane_spawn_spec(value, budget, depth + 1))
                .transpose()?,
        },
        g::OperationRef::OperationWorkspaceRename(value) => Operation::WorkspaceRename {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
            name: {
                let text = value.name()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationWorkspaceClose(value) => Operation::WorkspaceClose {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
        },
        g::OperationRef::OperationWindowCreate(value) => Operation::WindowCreate {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
            name: value
                .name()?
                .map(|value| -> Result<_> {
                    Ok({
                        let text = value;
                        budget.bytes(text.len())?;
                        text.to_owned()
                    })
                })
                .transpose()?,
            spec: read_pane_spawn_spec(value.spec()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationWindowRename(value) => Operation::WindowRename {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            window_id: {
                let text = value.window_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
            name: {
                let text = value.name()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationWindowClose(value) => Operation::WindowClose {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            window_id: {
                let text = value.window_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
        },
        g::OperationRef::OperationPaneSpawn(value) => Operation::PaneSpawn {
            workspace_id: value
                .workspace_id()?
                .map(|value| -> Result<_> {
                    Ok({
                        let text = value;
                        budget.bytes(text.len())?;
                        text.to_owned()
                    })
                })
                .transpose()?,
            window_id: value
                .window_id()?
                .map(|value| -> Result<_> {
                    Ok({
                        let text = value;
                        budget.bytes(text.len())?;
                        text.to_owned()
                    })
                })
                .transpose()?,
            expected_revision: value
                .expected_revision()?
                .map(|value| -> Result<_> { Ok(value.value()?) })
                .transpose()?,
            panes: {
                let entries = value.panes()?;
                budget.vector(entries.len(), std::mem::size_of::<PaneSpawnEntry>())?;
                entries
                    .iter()
                    .map(|entry| {
                        budget.node(depth + 1)?;
                        let entry = entry?;
                        let reference = entry.reference()?;
                        budget.bytes(reference.len())?;
                        Ok(PaneSpawnEntry {
                            reference: reference.to_owned(),
                            spec: read_pane_spawn_spec(entry.spec()?, budget, depth + 2)?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            },
            layout: value
                .layout()?
                .map(|layout| {
                    budget.node(depth + 1)?;
                    read_spawn_layout_node(layout.value()?, budget, depth + 2)
                })
                .transpose()?,
        },
        g::OperationRef::OperationPaneReopen(value) => Operation::PaneReopen {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            window_id: {
                let text = value.window_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            spec: read_pane_spawn_spec(value.spec()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationPaneTerminate(value) => Operation::PaneTerminate {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationPaneForget(value) => Operation::PaneForget {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationPaneRename(value) => Operation::PaneRename {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            title: {
                let text = value.title()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::OperationRef::OperationLayoutUpdate(value) => Operation::LayoutUpdate {
            workspace_id: {
                let text = value.workspace_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            window_id: {
                let text = value.window_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            expected_revision: value.expected_revision()?,
            layout: value
                .layout()?
                .map(|value| {
                    budget.node(depth + 1)?;
                    read_layout_node(value.value()?, budget, depth + 2)
                })
                .transpose()?,
        },
        g::OperationRef::OperationPane(value) => Operation::Pane {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            request: read_pane_request(value.request()?, budget, depth + 1)?,
        },
        g::OperationRef::OperationWait(value) => Operation::Wait {
            after: value.after()?,
            wait_ms: value.wait_ms()?,
        },
        g::OperationRef::OperationShutdown(_value) => Operation::Shutdown,
    })
}

pub(super) fn write_layout_node(
    builder: &mut Builder,
    value: &LayoutNode,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::LayoutNode>> {
    budget.node(depth)?;
    Ok(match value {
        LayoutNode::Leaf { pane_id } => {
            let pane_id = {
                budget.bytes(pane_id.len())?;
                builder.create_string(pane_id.as_str())
            };
            let offset = g::LayoutNodeLeaf::create(builder, pane_id);
            g::LayoutNode::create_layout_node_leaf(builder, offset)
        }
        LayoutNode::Graphical { pane_id } => {
            let pane_id = write_text(builder, pane_id, budget)?;
            let offset = g::LayoutNodeGraphical::create(builder, pane_id);
            g::LayoutNode::create_layout_node_graphical(builder, offset)
        }
        LayoutNode::Chat { pane_id } => {
            let pane_id = write_text(builder, pane_id, budget)?;
            let offset = g::LayoutNodeChat::create(builder, pane_id);
            g::LayoutNode::create_layout_node_chat(builder, offset)
        }
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let axis = write_axis(*axis);
            let ratio = *ratio;
            let first = write_layout_node(builder, first, budget, depth + 1)?;
            let second = write_layout_node(builder, second, budget, depth + 1)?;
            let offset = g::LayoutNodeSplit::create(builder, axis, ratio, first, second);
            g::LayoutNode::create_layout_node_split(builder, offset)
        }
    })
}

pub(super) fn read_layout_node(
    value: g::LayoutNodeRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<LayoutNode> {
    budget.node(depth)?;
    Ok(match value {
        g::LayoutNodeRef::LayoutNodeLeaf(value) => LayoutNode::Leaf {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::LayoutNodeRef::LayoutNodeGraphical(value) => LayoutNode::Graphical {
            pane_id: read_text(value.pane_id()?, budget)?,
        },
        g::LayoutNodeRef::LayoutNodeChat(value) => LayoutNode::Chat {
            pane_id: read_text(value.pane_id()?, budget)?,
        },
        g::LayoutNodeRef::LayoutNodeSplit(value) => LayoutNode::Split {
            axis: read_axis(value.axis()?),
            ratio: value.ratio()?,
            first: Box::new(read_layout_node(value.first()?, budget, depth + 1)?),
            second: Box::new(read_layout_node(value.second()?, budget, depth + 1)?),
        },
    })
}

fn write_graphical_placement(
    builder: &mut Builder,
    value: &GraphicalPlacement,
    budget: &mut Budget,
    depth: usize,
) -> Result<planus::Offset<g::GraphicalPlacement>> {
    budget.node(depth)?;
    let runtime = write_text(builder, &value.session_instance_id, budget)?;
    let workspace = write_text(builder, &value.workspace_id, budget)?;
    let window = write_text(builder, &value.window_id, budget)?;
    check_new_window(value)?;
    let split = value
        .split
        .as_ref()
        .map(|split| write_leaf_split(builder, split, budget, depth + 1))
        .transpose()?;
    Ok(g::GraphicalPlacement::create(
        builder,
        runtime,
        workspace,
        window,
        value.expected_revision,
        split,
        value.new_window,
    ))
}

fn read_graphical_placement(
    value: g::GraphicalPlacementRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<GraphicalPlacement> {
    budget.node(depth)?;
    let placement = GraphicalPlacement {
        session_instance_id: read_text(value.session_instance_id()?, budget)?,
        workspace_id: read_text(value.workspace_id()?, budget)?,
        window_id: read_text(value.window_id()?, budget)?,
        expected_revision: value.expected_revision()?,
        split: value
            .split()?
            .map(|split| read_leaf_split(split, budget, depth + 1))
            .transpose()?,
        new_window: value.new_window()?,
    };
    check_new_window(&placement)?;
    Ok(placement)
}

/// Older receivers ignore `new_window`, so it can't accompany a placement they
/// would act on.
fn check_new_window(value: &GraphicalPlacement) -> Result<()> {
    ensure!(
        !value.new_window || value.window_id.is_empty() && value.split.is_none(),
        "a new window takes neither window_id nor split"
    );
    Ok(())
}

fn write_leaf_split(
    builder: &mut Builder,
    split: &GraphicalSplit,
    budget: &mut Budget,
    depth: usize,
) -> Result<planus::Offset<g::GraphicalSplit>> {
    budget.node(depth)?;
    let pane = write_text(builder, &split.pane_id, budget)?;
    Ok(g::GraphicalSplit::create(
        builder,
        pane,
        write_axis(split.axis),
        split.ratio,
    ))
}

fn read_leaf_split(
    split: g::GraphicalSplitRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<GraphicalSplit> {
    budget.node(depth)?;
    Ok(GraphicalSplit {
        pane_id: read_text(split.pane_id()?, budget)?,
        axis: read_axis(split.axis()?),
        ratio: split.ratio()?,
    })
}

fn write_spawn_layout_node(
    builder: &mut Builder,
    value: &SpawnLayoutNode,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::SpawnLayoutNode>> {
    budget.node(depth)?;
    Ok(match value {
        SpawnLayoutNode::Existing { pane_id } => {
            budget.bytes(pane_id.len())?;
            let pane_id = builder.create_string(pane_id);
            let offset = g::SpawnLayoutNodeExisting::create(builder, pane_id);
            g::SpawnLayoutNode::create_spawn_layout_node_existing(builder, offset)
        }
        SpawnLayoutNode::New { reference } => {
            budget.bytes(reference.len())?;
            let reference = builder.create_string(reference);
            let offset = g::SpawnLayoutNodeNew::create(builder, reference);
            g::SpawnLayoutNode::create_spawn_layout_node_new(builder, offset)
        }
        SpawnLayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let first = write_spawn_layout_node(builder, first, budget, depth + 1)?;
            let second = write_spawn_layout_node(builder, second, budget, depth + 1)?;
            let offset =
                g::SpawnLayoutNodeSplit::create(builder, write_axis(*axis), *ratio, first, second);
            g::SpawnLayoutNode::create_spawn_layout_node_split(builder, offset)
        }
    })
}

pub(super) fn read_spawn_layout_node(
    value: g::SpawnLayoutNodeRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<SpawnLayoutNode> {
    budget.node(depth)?;
    Ok(match value {
        g::SpawnLayoutNodeRef::SpawnLayoutNodeExisting(value) => SpawnLayoutNode::Existing {
            pane_id: {
                let text = value.pane_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::SpawnLayoutNodeRef::SpawnLayoutNodeNew(value) => SpawnLayoutNode::New {
            reference: {
                let text = value.reference()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::SpawnLayoutNodeRef::SpawnLayoutNodeSplit(value) => SpawnLayoutNode::Split {
            axis: read_axis(value.axis()?),
            ratio: value.ratio()?,
            first: Box::new(read_spawn_layout_node(value.first()?, budget, depth + 1)?),
            second: Box::new(read_spawn_layout_node(value.second()?, budget, depth + 1)?),
        },
    })
}

fn write_native_conversation(
    builder: &mut Builder,
    value: &NativeConversation,
    budget: &mut Budget,
    depth: usize,
) -> Result<planus::Offset<g::NativeConversation>> {
    budget.node(depth)?;
    let id = write_text(builder, &value.id, budget)?;
    Ok(g::NativeConversation::create(
        builder,
        id,
        write_conversation_source(value.source),
        value.generation,
    ))
}

fn read_native_conversation(
    value: g::NativeConversationRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<NativeConversation> {
    budget.node(depth)?;
    Ok(NativeConversation {
        id: read_text(value.id()?, budget)?,
        source: read_conversation_source(value.source()?),
        generation: value.generation()?,
    })
}

pub(super) fn write_capture_event(
    builder: &mut Builder,
    value: &CaptureEvent,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::CaptureEvent>> {
    budget.node(depth)?;
    Ok(match value {
        CaptureEvent::Bind {
            conversation_id,
            source,
            expected_revision,
        } => {
            let conversation_id = {
                budget.bytes(conversation_id.len())?;
                builder.create_string(conversation_id.as_str())
            };
            let source = write_conversation_source(*source);
            let offset = g::CaptureEventBind::create(
                builder,
                conversation_id,
                source,
                expected_revision.is_some(),
                expected_revision.unwrap_or_default(),
            );
            g::CaptureEvent::create_capture_event_bind(builder, offset)
        }
        CaptureEvent::Unbind {
            conversation,
            expected_revision,
        } => {
            let conversation = conversation
                .as_ref()
                .map(|value| write_native_conversation(builder, value, budget, depth + 1))
                .transpose()?;
            let offset =
                g::CaptureEventUnbind::create(builder, conversation, true, *expected_revision);
            g::CaptureEvent::create_capture_event_unbind(builder, offset)
        }
        CaptureEvent::NativeContext {
            conversation,
            context_id,
        } => {
            let conversation = write_native_conversation(builder, conversation, budget, depth + 1)?;
            let context_id = write_text(builder, context_id, budget)?;
            let offset = g::CaptureEventNativeContext::create(builder, conversation, context_id);
            g::CaptureEvent::create_capture_event_native_context(builder, offset)
        }
        CaptureEvent::PromptSubmitted {
            conversation_id,
            source,
        } => {
            let conversation_id = write_text(builder, conversation_id, budget)?;
            let source = write_conversation_source(*source);
            let offset = g::CaptureEventPromptSubmitted::create(builder, conversation_id, source);
            g::CaptureEvent::create_capture_event_prompt_submitted(builder, offset)
        }
        CaptureEvent::StatusEnroll {
            conversation_id,
            source,
        } => {
            let conversation_id = write_text(builder, conversation_id, budget)?;
            let source = write_conversation_source(*source);
            let offset = g::CaptureEventStatusEnroll::create(builder, conversation_id, source);
            g::CaptureEvent::create_capture_event_status_enroll(builder, offset)
        }
        CaptureEvent::StatusReport {
            conversation_id,
            source,
            generation,
            status,
        } => {
            status.validate()?;
            let conversation_id = write_text(builder, conversation_id, budget)?;
            let source = write_conversation_source(*source);
            let state = match status.state {
                NativeStatusState::Idle => g::NativeStatusState::Idle,
                NativeStatusState::Working => g::NativeStatusState::Working,
                NativeStatusState::Done => g::NativeStatusState::Done,
                NativeStatusState::Blocked => g::NativeStatusState::Blocked,
                NativeStatusState::Error => g::NativeStatusState::Error,
                NativeStatusState::Clear => g::NativeStatusState::Clear,
            };
            let kind = match status.kind {
                None => g::NativeStatusKind::None,
                Some(NativeStatusKind::Permission) => g::NativeStatusKind::Permission,
                Some(NativeStatusKind::Question) => g::NativeStatusKind::Question,
                Some(NativeStatusKind::Auth) => g::NativeStatusKind::Auth,
            };
            let offset = g::CaptureEventStatusReport::create(
                builder,
                conversation_id,
                source,
                *generation,
                state,
                kind,
            );
            g::CaptureEvent::create_capture_event_status_report(builder, offset)
        }
        CaptureEvent::Model {
            conversation,
            context_id,
            model,
        } => {
            let conversation = write_native_conversation(builder, conversation, budget, depth + 1)?;
            let context_id = write_text(builder, context_id, budget)?;
            let model = write_model(builder, model.as_ref(), budget, depth + 1)?;
            let offset = g::CaptureEventModel::create(builder, conversation, context_id, model);
            g::CaptureEvent::create_capture_event_model(builder, offset)
        }
        CaptureEvent::Error { message } => {
            let message = {
                budget.bytes(message.len())?;
                builder.create_string(message.as_str())
            };
            let offset = g::CaptureEventError::create(builder, message);
            g::CaptureEvent::create_capture_event_error(builder, offset)
        }
        CaptureEvent::End => {
            let offset = g::CaptureEventEnd::create(builder);
            g::CaptureEvent::create_capture_event_end(builder, offset)
        }
    })
}

pub(super) fn read_capture_event(
    value: g::CaptureEventRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<CaptureEvent> {
    budget.node(depth)?;
    Ok(match value {
        g::CaptureEventRef::CaptureEventBind(value) => CaptureEvent::Bind {
            conversation_id: {
                let text = value.conversation_id()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
            source: read_conversation_source(value.source()?),
            expected_revision: value
                .has_expected_revision()?
                .then_some(value.expected_revision()?),
        },
        g::CaptureEventRef::CaptureEventUnbind(value) => {
            anyhow::ensure!(
                value.has_expected_revision()?,
                "capture unbind is missing its expected binding revision"
            );
            CaptureEvent::Unbind {
                conversation: value
                    .conversation()?
                    .map(|value| read_native_conversation(value, budget, depth + 1))
                    .transpose()?,
                expected_revision: value.expected_revision()?,
            }
        }
        g::CaptureEventRef::CaptureEventNativeContext(value) => CaptureEvent::NativeContext {
            conversation: read_native_conversation(value.conversation()?, budget, depth + 1)?,
            context_id: read_text(value.context_id()?, budget)?,
        },
        g::CaptureEventRef::CaptureEventPromptSubmitted(value) => CaptureEvent::PromptSubmitted {
            conversation_id: read_text(value.conversation_id()?, budget)?,
            source: read_conversation_source(value.source()?),
        },
        g::CaptureEventRef::CaptureEventStatusEnroll(value) => CaptureEvent::StatusEnroll {
            conversation_id: read_text(value.conversation_id()?, budget)?,
            source: read_conversation_source(value.source()?),
        },
        g::CaptureEventRef::CaptureEventStatusReport(value) => {
            let status = NativeStatus {
                state: match value.state()? {
                    g::NativeStatusState::Idle => NativeStatusState::Idle,
                    g::NativeStatusState::Working => NativeStatusState::Working,
                    g::NativeStatusState::Done => NativeStatusState::Done,
                    g::NativeStatusState::Blocked => NativeStatusState::Blocked,
                    g::NativeStatusState::Error => NativeStatusState::Error,
                    g::NativeStatusState::Clear => NativeStatusState::Clear,
                },
                kind: match value.kind()? {
                    g::NativeStatusKind::None => None,
                    g::NativeStatusKind::Permission => Some(NativeStatusKind::Permission),
                    g::NativeStatusKind::Question => Some(NativeStatusKind::Question),
                    g::NativeStatusKind::Auth => Some(NativeStatusKind::Auth),
                },
            };
            status.validate()?;
            CaptureEvent::StatusReport {
                conversation_id: read_text(value.conversation_id()?, budget)?,
                source: read_conversation_source(value.source()?),
                generation: value.generation()?,
                status,
            }
        }
        g::CaptureEventRef::CaptureEventModel(value) => CaptureEvent::Model {
            conversation: read_native_conversation(value.conversation()?, budget, depth + 1)?,
            context_id: read_text(value.context_id()?, budget)?,
            model: read_model(value.model()?, budget, depth + 1)?,
        },
        g::CaptureEventRef::CaptureEventError(value) => CaptureEvent::Error {
            message: {
                let text = value.message()?;
                budget.bytes(text.len())?;
                text.to_owned()
            },
        },
        g::CaptureEventRef::CaptureEventEnd(_value) => CaptureEvent::End,
    })
}

pub(super) fn write_request_failure(
    builder: &mut Builder,
    value: &RequestFailure,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::RequestFailure>> {
    budget.node(depth)?;
    Ok(match value {
        RequestFailure::SessionClosing { outcome } => {
            let outcome = write_request_outcome(*outcome);
            let offset = g::RequestFailureSessionClosing::create(builder, outcome);
            g::RequestFailure::create_request_failure_session_closing(builder, offset)
        }
        RequestFailure::Busy { target_id } => {
            let target_id = write_text(builder, target_id, budget)?;
            let offset = g::RequestFailureBusy::create(builder, target_id);
            g::RequestFailure::create_request_failure_busy(builder, offset)
        }
        RequestFailure::AuthorityChanged { reason } => {
            let reason = match reason {
                crate::RequestAuthorityLoss::AttachmentRetired => {
                    g::RequestAuthorityLoss::AttachmentRetired
                }
                crate::RequestAuthorityLoss::SessionIdentityMismatch => {
                    g::RequestAuthorityLoss::SessionIdentityMismatch
                }
            };
            let offset = g::RequestFailureAuthorityChanged::create(builder, reason);
            g::RequestFailure::create_request_failure_authority_changed(builder, offset)
        }
        RequestFailure::ManagedLaunchRejected { reason } => {
            use crate::ManagedLaunchRejection as Reason;
            let reason = match reason {
                Reason::HarnessUnavailable => g::ManagedLaunchRejection::HarnessUnavailable,
                Reason::WorkspaceChanged => g::ManagedLaunchRejection::WorkspaceChanged,
                Reason::NotStarted => g::ManagedLaunchRejection::NotStarted,
            };
            let offset = g::RequestFailureManagedLaunchRejected::create(builder, reason);
            g::RequestFailure::create_request_failure_managed_launch_rejected(builder, offset)
        }
    })
}

pub(super) fn read_request_failure(
    value: g::RequestFailureRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<RequestFailure> {
    budget.node(depth)?;
    Ok(match value {
        g::RequestFailureRef::RequestFailureSessionClosing(value) => {
            RequestFailure::SessionClosing {
                outcome: read_request_outcome(value.outcome()?),
            }
        }
        g::RequestFailureRef::RequestFailureBusy(value) => RequestFailure::Busy {
            target_id: read_text(value.target_id()?, budget)?,
        },
        g::RequestFailureRef::RequestFailureAuthorityChanged(value) => {
            RequestFailure::AuthorityChanged {
                reason: match value.reason()? {
                    g::RequestAuthorityLoss::AttachmentRetired => {
                        crate::RequestAuthorityLoss::AttachmentRetired
                    }
                    g::RequestAuthorityLoss::SessionIdentityMismatch => {
                        crate::RequestAuthorityLoss::SessionIdentityMismatch
                    }
                    g::RequestAuthorityLoss::Unspecified => {
                        anyhow::bail!("authority refusal omitted its reason")
                    }
                },
            }
        }
        g::RequestFailureRef::RequestFailureManagedLaunchRejected(value) => {
            use crate::ManagedLaunchRejection as Reason;
            RequestFailure::ManagedLaunchRejected {
                reason: match value.reason()? {
                    g::ManagedLaunchRejection::HarnessUnavailable => Reason::HarnessUnavailable,
                    g::ManagedLaunchRejection::WorkspaceChanged => Reason::WorkspaceChanged,
                    g::ManagedLaunchRejection::NotStarted => Reason::NotStarted,
                    g::ManagedLaunchRejection::Unspecified => {
                        anyhow::bail!("managed launch refusal omitted its reason")
                    }
                },
            }
        }
    })
}

fn write_ci_text(
    builder: &mut Builder,
    budget: &mut Budget,
    text: &str,
) -> Result<planus::Offset<str>> {
    budget.bytes(text.len())?;
    Ok(builder.create_string(text))
}

fn read_ci_text(text: &str, budget: &mut Budget) -> Result<String> {
    budget.bytes(text.len())?;
    Ok(text.to_owned())
}
