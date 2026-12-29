use super::*;
use bkpr_protocol::display::DisplayTarget;
use std::os::unix::{fs::FileTypeExt, net::SocketAddr};

const MAX_GRAPHICAL_PANES: usize = 128;
#[cfg(target_os = "linux")]
const MAX_MANAGED_STARTUPS: usize = 4;
const REPLACE_NEEDS_GRAPHICS: &str = "replacing this pane requires a focused Kitty-capable Bkpr view; use --right, --down, or --window";

struct GuiOrigin<'a> {
    peer: &'a crate::harness::Peer,
    execution: context::ForegroundPane,
    mode: GuiPlacement,
    workspace_revision: u64,
    focus: Option<crate::authority::TerminalFocus>,
}

impl GuiOrigin<'_> {
    fn focus(&self) -> Option<&crate::authority::TerminalFocus> {
        let captured = self.focus.as_ref()?;
        self.execution
            .pane
            .shared
            .authority
            .lock()
            .unwrap()
            .matches_terminal_focus(captured)
            .then_some(captured)
    }

    fn check(&self, state: &State, placement: &GraphicalPlacement) -> Result<()> {
        let terminal = self.execution.current(state)?;
        ensure!(
            terminal.workspace_id.as_deref() == Some(&placement.workspace_id)
                && terminal.window_id.as_deref() == Some(&placement.window_id),
            "launching pane changed ownership"
        );
        let workspace = state
            .record
            .registry
            .workspaces
            .iter()
            .find(|ws| ws.id == placement.workspace_id)
            .context("unknown workspace")?;
        if self.mode == GuiPlacement::Window {
            ensure!(
                workspace.revision == self.workspace_revision,
                "stale graphical workspace revision"
            );
        }
        let window = workspace
            .windows
            .iter()
            .find(|win| win.id == placement.window_id)
            .context("unknown window")?;
        ensure!(
            window.revision == placement.expected_revision,
            "stale graphical window revision"
        );
        ensure!(
            window
                .layout
                .as_ref()
                .is_some_and(|node| node.contains(&terminal.id)),
            "launching terminal is not displayed in its owning window"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct GuiReplacement {
    pub(super) shell_id: String,
    shell: std::sync::Weak<crate::Shared>,
    window_id: String,
    recipient: std::sync::Weak<sessions::ClientLease>,
}

impl GuiReplacement {
    pub(super) fn is_placed(&self, registry: &RegistrySnapshot, id: &str) -> bool {
        let Some(gui) = registry.graphical_panes.iter().find(|pane| pane.id == id) else {
            return false;
        };
        gui.window_id == self.window_id
            && registry.panes.iter().any(|pane| {
                pane.id == self.shell_id
                    && pane.workspace_id.as_deref() == Some(&gui.workspace_id)
                    && pane.window_id.as_deref() == Some(&gui.window_id)
            })
            && registry
                .workspaces
                .iter()
                .find(|ws| ws.id == gui.workspace_id)
                .and_then(|ws| ws.windows.iter().find(|win| win.id == gui.window_id))
                .and_then(|win| win.layout.as_ref())
                .is_some_and(|layout| layout.contains(id) && !layout.contains(&self.shell_id))
    }

    fn can_restore(&self, state: &State, gui: &str) -> bool {
        self.is_placed(&state.record.registry, gui)
            && !state.closing_panes.contains(&self.shell_id)
            && !state.closing_document_panes.contains(&self.shell_id)
            && state.live.get(&self.shell_id).is_some_and(|pane| {
                !pane
                    .shared
                    .finished
                    .load(std::sync::atomic::Ordering::Acquire)
                    && self.shell.ptr_eq(&Arc::downgrade(&pane.shared))
            })
    }
}

pub(super) fn display_target(pane: &GraphicalPaneInfo, session_instance_id: &str) -> DisplayTarget {
    DisplayTarget {
        session_instance_id: session_instance_id.into(),
        pane_id: pane.id.clone(),
        source_id: pane.source.id.clone(),
        source_generation: pane.source.generation,
    }
}

pub(super) struct GraphicalSource {
    locator: SocketLocator,
    pub(super) access: Arc<display_access::Access>,
    #[cfg(target_os = "linux")]
    managed: Option<Arc<crate::managed_x11::ManagedX11>>,
}

impl GraphicalSource {
    fn is_managed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.managed.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    fn exited(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.managed
                .as_ref()
                .is_some_and(|display| display.exited())
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub(super) fn request_stop(&self) {
        self.access.stop();
        #[cfg(target_os = "linux")]
        if let Some(owned) = &self.managed {
            owned.request_stop();
        }
    }

    pub(super) fn wait_stopped(&self, deadline: std::time::Instant) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(owned) = &self.managed {
            return owned.wait_stopped(deadline);
        }
        let _ = deadline;
        Ok(())
    }

    pub(super) async fn connect_display(&self) -> Result<tokio::net::UnixStream> {
        let socket = tokio::net::UnixStream::connect(&self.locator.path).await?;
        ensure!(
            SocketStamp::read(&self.locator.path)? == self.locator.stamp && !self.exited(),
            "RFB source changed during connection admission"
        );
        #[cfg(target_os = "linux")]
        let password = self
            .managed
            .as_ref()
            .map(|display| display.endpoint().1.to_string());
        #[cfg(not(target_os = "linux"))]
        let password = None;
        Ok(bkpr_rfb::authenticate_stream(socket, password).await?)
    }

    pub(super) fn open_viewport_host(&self) -> Result<tokio::net::UnixStream> {
        #[cfg(target_os = "linux")]
        if let Some(owned) = &self.managed {
            ensure!(!owned.exited(), "private Xvnc has already exited");
            return owned.open_viewport_host();
        }
        bail!("external display cannot be resized")
    }

    pub(super) fn supports_control(&self) -> bool {
        self.is_managed()
    }
}

pub(super) fn cleanup_deadline() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(3)
}

struct SocketLocator {
    path: Arc<Path>,
    stamp: SocketStamp,
}

#[derive(PartialEq, Eq)]
struct SocketStamp {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

impl SocketLocator {
    fn register(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "RFB socket must be an absolute owner-host path"
        );
        let name = path.file_name().context("missing RFB socket name")?;
        let parent = path.parent().context("missing RFB socket parent")?;
        let path = fs::canonicalize(parent)
            .context("resolve RFB socket parent")?
            .join(name);
        SocketAddr::from_pathname(&path).context("invalid RFB socket path")?;
        let stamp = SocketStamp::read(&path)?;
        Ok(Self {
            path: Arc::from(path),
            stamp,
        })
    }
}

impl SocketStamp {
    fn read(path: &Path) -> Result<Self> {
        let uid = rustix::process::geteuid().as_raw();
        let parent = fs::symlink_metadata(path.parent().expect("registered path has a parent"))
            .context("read RFB socket parent")?;
        ensure!(
            parent.is_dir() && parent.uid() == uid && parent.mode() & 0o077 == 0,
            "RFB socket parent must be private and current-user-owned"
        );
        let socket = fs::symlink_metadata(path).context("read RFB socket")?;
        ensure!(
            socket.file_type().is_socket()
                && socket.uid() == uid
                && socket.mode() & 0o077 == 0
                && socket.nlink() == 1,
            "RFB socket must be private, current-user-owned, and not a link"
        );
        Ok(Self {
            device: socket.dev(),
            inode: socket.ino(),
            changed: (socket.ctime(), socket.ctime_nsec()),
        })
    }
}

impl Registry {
    pub(super) fn attach_external_graphical(
        &self,
        spec: GraphicalAttachSpec,
        client: Option<&sessions::ClientLease>,
    ) -> Result<Value> {
        let GraphicalAttachSpec {
            placement,
            title,
            socket,
        } = spec;
        ensure!(
            placement.session_instance_id == self.inner.session.session_instance_id,
            "graphical target belongs to another session runtime"
        );
        valid_name(&title)?;
        let source = GraphicalSource {
            locator: SocketLocator::register(&socket)?,
            access: Arc::new(display_access::Access::new(None)),
            #[cfg(target_os = "linux")]
            managed: None,
        };
        self.register_graphical(placement, title, Arc::new(source), client, None, None)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn launch_pane_gui(
        &self,
        peer: &crate::harness::Peer,
        mode: GuiPlacement,
        argv: Vec<String>,
        cwd: PathBuf,
    ) -> Result<Value> {
        let execution = self.foreground_pane(peer)?;
        let focus = execution
            .pane
            .shared
            .authority
            .lock()
            .unwrap()
            .terminal_focus();
        ensure!(
            mode != GuiPlacement::Replace || focus.is_some(),
            REPLACE_NEEDS_GRAPHICS
        );
        let (placement, workspace_revision) = {
            let state = self.inner.state.lock().unwrap();
            let info = execution.current(&state)?;
            let workspace = state
                .record
                .registry
                .workspaces
                .iter()
                .find(|ws| Some(&ws.id) == info.workspace_id.as_ref())
                .context("launching pane has no owning workspace")?;
            let window = workspace
                .windows
                .iter()
                .find(|win| Some(&win.id) == info.window_id.as_ref())
                .context("launching pane has no owning window")?;
            let split = match mode {
                GuiPlacement::Right => Some(Axis::Horizontal),
                GuiPlacement::Down => Some(Axis::Vertical),
                GuiPlacement::Replace | GuiPlacement::Window => None,
            }
            .map(|axis| GraphicalSplit {
                pane_id: info.id.clone(),
                axis,
                ratio: 500,
            });
            (
                GraphicalPlacement {
                    session_instance_id: self.inner.session.session_instance_id.clone(),
                    workspace_id: workspace.id.clone(),
                    window_id: window.id.clone(),
                    expected_revision: window.revision,
                    split,
                    new_window: false,
                },
                workspace.revision,
            )
        };
        let basename = argv
            .first()
            .and_then(|arg| Path::new(arg).file_name())
            .and_then(|name| name.to_str())
            .filter(|name| valid_name(name).is_ok());
        let spec = GraphicalLaunchSpec {
            placement,
            title: basename.unwrap_or("Graphical app").to_owned(),
            argv,
            cwd,
            width: 1280,
            height: 720,
            shell_command: None,
        };
        self.launch_graphical(
            spec,
            None,
            None,
            Some(GuiOrigin {
                peer,
                execution,
                mode,
                workspace_revision,
                focus,
            }),
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) fn launch_managed_graphical(
        &self,
        spec: GraphicalLaunchSpec,
        client: Option<&sessions::ClientLease>,
        control: Option<&control::ControlOrigin<'_>>,
    ) -> Result<Value> {
        self.launch_graphical(spec, client, control, None)
    }

    #[cfg(target_os = "linux")]
    fn launch_graphical(
        &self,
        spec: GraphicalLaunchSpec,
        client: Option<&sessions::ClientLease>,
        control: Option<&control::ControlOrigin<'_>>,
        origin: Option<GuiOrigin<'_>>,
    ) -> Result<Value> {
        let GraphicalLaunchSpec {
            placement,
            title,
            argv,
            cwd,
            width,
            height,
            shell_command,
        } = spec;
        ensure!(
            placement.session_instance_id == self.inner.session.session_instance_id,
            "graphical target belongs to another session runtime"
        );
        valid_name(&title)?;
        let shell_argv = if let Some(command) = &shell_command {
            use std::ffi::OsStr;

            ensure!(
                client.is_some() && control.is_none(),
                "shell command launch requires a registered user attachment"
            );
            ensure!(
                argv.is_empty() && !command.trim().is_empty(),
                "enter a shell command without explicit argv"
            );
            let shell = self
                .inner
                .spawn_defaults
                .get()
                .and_then(|defaults| defaults.shell.as_deref())
                .context(
                    "the owning session has no configured shell; reopen it with a compatible Bkpr",
                )?;
            let native = [shell.as_os_str(), OsStr::new("-c"), OsStr::new(command)];
            validate_spawn_command(&native, &cwd)?;
            Some(native)
        } else {
            validate_spawn_command(&argv, &cwd)?;
            None
        };
        crate::managed_x11::validate_geometry(width, height)?;
        ensure!(
            control.is_none_or(|origin| origin.launch.binding_guard.is_some()),
            "agent graphical launch requires an exact native binding guard"
        );
        self.observe_control(control)?;
        let reservation = {
            let _transaction = self.inner.transaction.lock().unwrap();
            self.authorize_control(control)?;
            let mut state = self.inner.state.lock().unwrap();
            self.check_graphical_admission(&state, &placement, client, false)?;
            if let Some(origin) = &origin {
                origin.check(&state, &placement)?;
            } else {
                check_placement(&state.record.registry, &placement)?;
            }
            ensure!(
                state.spawning_graphical < MAX_MANAGED_STARTUPS,
                "managed display startup capacity reached"
            );
            state
                .spawn_workspaces
                .insert(placement.workspace_id.clone());
            state.spawning += 1;
            state.spawning_graphical += 1;
            SpawnReservation {
                inner: self.inner.clone(),
                workspace_id: Some(placement.workspace_id.clone()),
                resume_pane: None,
                committed: false,
                count: 1,
                graphical: true,
            }
        };
        let display = Arc::new(match shell_argv {
            Some(argv) => crate::managed_x11::ManagedX11::launch(&cwd, (width, height), &argv)?,
            None => crate::managed_x11::ManagedX11::launch(&cwd, (width, height), &argv)?,
        });
        let result = (|| {
            let locator = SocketLocator::register(display.endpoint().0)?;
            self.observe_control(control)?;
            let controller = control.map(|origin| {
                (
                    bkpr_protocol::display::DisplayAgent {
                        launch_id: origin.launch.grant.launch_id.clone(),
                        binding_generation: origin.launch.binding_generation,
                    },
                    origin.lease.clone(),
                )
            });
            let source = Arc::new(GraphicalSource {
                locator,
                access: Arc::new(display_access::Access::new(controller)),
                managed: Some(display.clone()),
            });
            self.register_graphical(placement, title, source, client, control, origin.as_ref())
        })();
        if result.is_err() {
            display.request_stop();
            display
                .wait_stopped(cleanup_deadline())
                .context("rolling back unpublished display")?;
        }
        drop(reservation);
        result
    }

    fn check_graphical_admission(
        &self,
        state: &State,
        placement: &GraphicalPlacement,
        client: Option<&sessions::ClientLease>,
        owns_startup_reservation: bool,
    ) -> Result<()> {
        healthy(state)?;
        ensure!(
            !state.closing && !self.session_end_requested(),
            SessionClosing("session is closing")
        );
        if let Some(client) = client {
            client.ensure_active()?;
        }
        if owns_startup_reservation {
            ensure!(
                state.spawn_workspaces.contains(&placement.workspace_id)
                    && !state.closing_workspaces.contains(&placement.workspace_id),
                "managed display startup reservation ended"
            );
        } else {
            workspace_available(state, &placement.workspace_id)?;
        }
        window_available(state, &placement.window_id)?;
        ensure!(
            state.graphical_sources.len() < MAX_GRAPHICAL_PANES,
            "graphical pane capacity reached"
        );
        Ok(())
    }

    fn register_graphical(
        &self,
        placement: GraphicalPlacement,
        title: String,
        source: Arc<GraphicalSource>,
        client: Option<&sessions::ClientLease>,
        control: Option<&control::ControlOrigin<'_>>,
        origin: Option<&GuiOrigin<'_>>,
    ) -> Result<Value> {
        let transaction = self.inner.transaction.lock().unwrap();
        self.authorize_control(control)?;
        if let Some(origin) = origin {
            origin.execution.check_peer(origin.peer)?;
        }
        let mut next = {
            let state = self.inner.state.lock().unwrap();
            self.check_graphical_admission(&state, &placement, client, source.is_managed())?;
            if let Some(origin) = origin {
                origin.check(&state, &placement)?;
            }
            ensure!(
                origin.is_none() || !source.exited(),
                "managed display exited before registration"
            );
            state.record.clone()
        };
        let GraphicalPlacement {
            workspace_id,
            window_id,
            expected_revision,
            split,
            new_window,
            ..
        } = placement;
        check_new_window(
            &next.registry,
            &workspace_id,
            &window_id,
            expected_revision,
            split.as_ref(),
            new_window,
        )?;
        let pane_id = Uuid::new_v4().to_string();
        let generation = next_revision(next.registry.revision)?;
        let owner = next
            .registry
            .workspaces
            .iter_mut()
            .find(|w| w.id == workspace_id)
            .context("unknown workspace")?;
        let (window, window_id) =
            if new_window || origin.is_some_and(|origin| origin.mode == GuiPlacement::Window) {
                let name = available_name(
                    None,
                    "Graphical app",
                    owner.windows.iter().map(|window| window.name.as_str()),
                )?;
                let id = Uuid::new_v4().to_string();
                owner.windows.push(Window {
                    id: id.clone(),
                    name,
                    revision: 0,
                    layout: None,
                });
                (owner.windows.last_mut().expect("new graphical window"), id)
            } else {
                (window(owner, &window_id, expected_revision)?, window_id)
            };
        let leaf = LayoutNode::Graphical {
            pane_id: pane_id.clone(),
        };
        match (window.layout.as_mut(), split) {
            (Some(layout), None)
                if origin.is_some_and(|origin| origin.mode == GuiPlacement::Replace) =>
            {
                let origin = origin.expect("replacement origin");
                let focus = origin.focus().context(REPLACE_NEEDS_GRAPHICS)?;
                let target = find_leaf(layout, &origin.execution.id)
                    .context("launching pane is no longer displayed")?;
                *target = leaf;
                next.gui_replacements.insert(
                    pane_id.clone(),
                    GuiReplacement {
                        shell_id: origin.execution.id.clone(),
                        shell: Arc::downgrade(&origin.execution.pane.shared),
                        window_id: window_id.clone(),
                        recipient: Arc::downgrade(&focus.client),
                    },
                );
            }
            (None, None) => window.layout = Some(leaf),
            (Some(layout), Some(split)) => split_leaf(layout, &split, leaf)?,
            _ => bail!("select a split target exactly when the owning window has a layout"),
        }
        window.revision = next_revision(window.revision)?;
        owner.revision = next_revision(owner.revision)?;
        next.registry.revision = generation;
        let pane = GraphicalPaneInfo {
            id: pane_id.clone(),
            workspace_id,
            window_id,
            title,
            source: GraphicalSourceIdentity {
                id: Uuid::new_v4().to_string(),
                generation,
            },
            managed: source.is_managed(),
        };
        let target = display_target(&pane, &self.inner.session.session_instance_id);
        next.registry.graphical_panes.push(pane);
        validate_record(&next)?;
        let receipt = commit_projected(
            &self.inner,
            next,
            |state| {
                state
                    .graphical_sources
                    .insert(pane_id.clone(), source.clone());
                if let Some(origin) = origin
                    && let Some(focus) = origin.focus()
                {
                    let pane = state
                        .record
                        .registry
                        .graphical_panes
                        .last()
                        .expect("registered display");
                    *focus.client.gui_selection.lock().unwrap() = Some(GuiSelection {
                        revision: generation,
                        from_pane: origin.execution.id.clone(),
                        from_view: Some(focus.view.clone()),
                        workspace_id: pane.workspace_id.clone(),
                        window_id: pane.window_id.clone(),
                        pane_id: pane_id.clone(),
                    });
                }
            },
            |state| {
                let pane = state
                    .record
                    .registry
                    .graphical_panes
                    .last()
                    .expect("registered display");
                json!({"registry": registry_snapshot(state), "pane_id": pane_id, "display_target": target,
                    "workspace_id": pane.workspace_id, "window_id": pane.window_id})
            },
        )?;
        drop(transaction);
        #[cfg(target_os = "linux")]
        if let Some(owned) = &source.managed {
            let weak = Arc::downgrade(&self.inner);
            let exact = Arc::downgrade(&source);
            owned.on_exit(move || {
                if let (Some(inner), Some(exact)) = (weak.upgrade(), exact.upgrade()) {
                    let registry = Self {
                        inner,
                        fresh: false,
                        lifecycle_owner: false,
                    };
                    let _ = registry.close_graphical_inner(&pane_id, FULL_REPLY, Some(&exact));
                }
            });
        }
        Ok(receipt)
    }

    #[cfg(test)]
    pub(in crate::registry) fn check_external_graphical_source(
        &self,
        session_instance_id: &str,
        pane_id: &str,
        identity: &GraphicalSourceIdentity,
    ) -> Result<()> {
        let source = self.resolve_graphical_source(session_instance_id, pane_id, identity)?;
        ensure!(!source.is_managed(), "graphical source is not external");
        Ok(())
    }

    pub(super) fn resolve_graphical_source(
        &self,
        session_instance_id: &str,
        pane_id: &str,
        identity: &GraphicalSourceIdentity,
    ) -> Result<Arc<GraphicalSource>> {
        ensure!(
            session_instance_id == self.inner.session.session_instance_id,
            "graphical source belongs to another session runtime"
        );
        let lookup = |state: &State| -> Result<Arc<GraphicalSource>> {
            healthy(state)?;
            ensure!(
                !state.closing && !state.closing_document_panes.contains(pane_id),
                "graphical pane is closing"
            );
            ensure!(
                state
                    .record
                    .registry
                    .graphical_panes
                    .iter()
                    .any(|pane| pane.id == pane_id && pane.source == *identity),
                "graphical source registration is not current"
            );
            state
                .graphical_sources
                .get(pane_id)
                .cloned()
                .context("graphical source is unavailable")
        };
        let source = lookup(&self.inner.state.lock().unwrap())?;
        ensure!(!source.exited(), "managed display has exited");
        ensure!(
            SocketStamp::read(&source.locator.path)? == source.locator.stamp,
            "RFB socket was replaced"
        );
        ensure!(
            Arc::ptr_eq(&source, &lookup(&self.inner.state.lock().unwrap())?) && !source.exited(),
            "graphical source registration changed"
        );
        Ok(source)
    }

    pub(super) fn close_graphical(
        &self,
        id: &str,
        support: wire::ReplySupport,
    ) -> Result<Option<Value>> {
        self.close_graphical_inner(id, support, None)
    }

    fn close_graphical_inner(
        &self,
        id: &str,
        support: wire::ReplySupport,
        exact: Option<&Arc<GraphicalSource>>,
    ) -> Result<Option<Value>> {
        let transaction = self.inner.transaction.lock().unwrap();
        let (mut next, info, source, restore) = {
            let state = self.inner.state.lock().unwrap();
            healthy(&state)?;
            let Some(info) = state
                .record
                .registry
                .graphical_panes
                .iter()
                .find(|pane| pane.id == id)
            else {
                return Ok(None);
            };
            let source = state
                .graphical_sources
                .get(id)
                .context("missing graphical source")?;
            if exact.is_some_and(|exact| {
                !Arc::ptr_eq(source, exact)
                    || state.closing
                    || state.closing_document_panes.contains(id)
                    || state.spawn_workspaces.contains(&info.workspace_id)
                    || state.restore_batch
                    || workspace_creation_pending(&state)
            }) {
                return Ok(None);
            }
            require_graphical_support(support.graphical_panes)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            workspace_available(&state, &info.workspace_id)?;
            window_available(&state, &info.window_id)?;
            let restore = state
                .record
                .gui_replacements
                .get(id)
                .is_some_and(|entry| entry.can_restore(&state, id));
            (state.record.clone(), info.clone(), source.clone(), restore)
        };
        let restored = next.gui_replacements.remove(id).filter(|_| restore);
        if let Some(entry) = &restored {
            let slot = next
                .registry
                .workspaces
                .iter_mut()
                .find(|ws| ws.id == info.workspace_id)
                .and_then(|ws| ws.windows.iter_mut().find(|win| win.id == info.window_id))
                .and_then(|win| win.layout.as_mut())
                .and_then(|layout| find_leaf(layout, id))
                .context("replacement leaf disappeared during close")?;
            *slot = LayoutNode::Leaf {
                pane_id: entry.shell_id.clone(),
            };
        }
        let retired_workspace = close_membership(&mut next.registry, id)?;
        {
            let state = self.inner.state.lock().unwrap();
            if workspace_creation_pending(&state) {
                let available_window_remains = next
                    .registry
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == info.workspace_id)
                    .is_some_and(|workspace| {
                        workspace.windows.iter().any(|window| {
                            !state.closing_windows.contains(&window.id)
                                && !chat::sole_member(&next.registry, &workspace.id, &window.id)
                        })
                    });
                ensure!(
                    available_window_remains,
                    "session busy: workspace creation in progress"
                );
            }
        }
        next.registry.revision = next_revision(next.registry.revision)?;
        let generation = next.registry.revision;
        validate_record(&next)?;
        let receipt = commit_projected(
            &self.inner,
            next,
            |state| {
                state.graphical_sources.remove(id);
                if let Some(entry) = &restored
                    && let Some(client) = entry.recipient.upgrade()
                    && client.is_active()
                {
                    *client.gui_selection.lock().unwrap() = Some(GuiSelection {
                        revision: generation,
                        from_pane: id.to_owned(),
                        from_view: None,
                        workspace_id: info.workspace_id.clone(),
                        window_id: info.window_id.clone(),
                        pane_id: entry.shell_id.clone(),
                    });
                }
                if retired_workspace {
                    self.inner.channels.retire_workspace();
                }
            },
            |state| {
                json!({"registry":registry_snapshot(state), "pane_id":id,
            "workspace_id":info.workspace_id, "window_id":info.window_id})
            },
        )?;
        drop(transaction);
        source.request_stop();
        let cleanup = source.wait_stopped(cleanup_deadline());
        self.notify_session_end();
        cleanup.context("graphical pane closed but display cleanup failed")?;
        Ok(Some(receipt))
    }

    pub(super) fn drain_graphical_completions(&self) -> Result<bool> {
        let pending = {
            let state = self.inner.state.lock().unwrap();
            state
                .graphical_sources
                .iter()
                .filter(|(_, source)| source.exited())
                .map(|(id, source)| (id.clone(), source.clone()))
                .collect::<Vec<_>>()
        };
        let mut retired = false;
        for (pane, source) in pending {
            retired |= self
                .close_graphical_inner(&pane, FULL_REPLY, Some(&source))?
                .is_some();
        }
        Ok(retired)
    }
}

fn check_new_window(
    registry: &RegistrySnapshot,
    workspace_id: &str,
    window_id: &str,
    expected_revision: u64,
    split: Option<&GraphicalSplit>,
    new_window: bool,
) -> Result<()> {
    if !new_window {
        return Ok(());
    }
    ensure!(
        window_id.is_empty() && split.is_none(),
        "a new window takes neither window_id nor split"
    );
    let workspace = registry
        .workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .context("unknown workspace")?;
    ensure!(
        workspace.revision == expected_revision,
        "stale workspace revision for {workspace_id}: current {}",
        workspace.revision
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_placement(registry: &RegistrySnapshot, placement: &GraphicalPlacement) -> Result<()> {
    check_new_window(
        registry,
        &placement.workspace_id,
        &placement.window_id,
        placement.expected_revision,
        placement.split.as_ref(),
        placement.new_window,
    )?;
    if placement.new_window {
        return Ok(());
    }
    let window = registry
        .workspaces
        .iter()
        .find(|ws| ws.id == placement.workspace_id)
        .context("unknown workspace")?
        .windows
        .iter()
        .find(|window| window.id == placement.window_id)
        .context("unknown window")?;
    ensure!(
        window.revision == placement.expected_revision,
        "stale graphical window revision"
    );
    match (window.layout.as_ref(), placement.split.as_ref()) {
        (None, None) => Ok(()),
        (Some(layout), Some(split)) => {
            ensure!(
                (1..1000).contains(&split.ratio),
                "split ratio must be 1..999 thousandths"
            );
            ensure!(
                layout.contains(&split.pane_id),
                "split target is not a leaf of the owning window"
            );
            Ok(())
        }
        _ => bail!("select a split target exactly when the owning window has a layout"),
    }
}

fn find_leaf<'a>(layout: &'a mut LayoutNode, id: &str) -> Option<&'a mut LayoutNode> {
    match layout {
        LayoutNode::Split { first, second, .. } => {
            find_leaf(first, id).or_else(|| find_leaf(second, id))
        }
        leaf => (leaf.pane_id() == Some(id)).then_some(leaf),
    }
}

/// Split an existing leaf, placing `added` second.
pub(super) fn split_leaf(
    layout: &mut LayoutNode,
    split: &GraphicalSplit,
    added: LayoutNode,
) -> Result<()> {
    ensure!(
        (1..1000).contains(&split.ratio),
        "split ratio must be 1..999 thousandths"
    );
    let target = find_leaf(layout, &split.pane_id)
        .context("split target is not a leaf of the owning window")?;
    let first = target.clone();
    *target = LayoutNode::Split {
        axis: split.axis,
        ratio: split.ratio,
        first: Box::new(first),
        second: Box::new(added),
    };
    Ok(())
}

pub(super) fn require_graphical_support(supported: bool) -> Result<()> {
    ensure!(
        supported,
        "this operation requires a graphical-pane-capable user client"
    );
    Ok(())
}

pub(super) fn guard_graphical_window(
    registry: &RegistrySnapshot,
    supported: bool,
    workspace: &str,
    window: Option<&str>,
) -> Result<()> {
    if !supported
        && registry.graphical_panes.iter().any(|pane| {
            pane.workspace_id == workspace && window.is_none_or(|id| id == pane.window_id)
        })
    {
        require_graphical_support(false)?;
    }
    Ok(())
}

pub(super) struct DurableWorkspaces<'a>(pub(super) &'a Record);

impl Serialize for DurableWorkspaces<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let registry = &self.0.registry;
        if registry.graphical_panes.is_empty() {
            return registry.workspaces.serialize(serializer);
        }
        let mut sequence = serializer.serialize_seq(None)?;
        for workspace in &registry.workspaces {
            if !has_display(registry, &workspace.id) {
                sequence.serialize_element(workspace)?;
                continue;
            }
            if !retains_workspace(self.0, workspace) {
                continue;
            }
            let windows = DurableWindows {
                workspace_id: &workspace.id,
                windows: &workspace.windows,
                registry,
                replacements: &self.0.gui_replacements,
            };
            sequence.serialize_element(&DurableWorkspace {
                id: &workspace.id,
                name: &workspace.name,
                revision: workspace.revision,
                windows,
            })?;
        }
        sequence.end()
    }
}

fn has_display(registry: &RegistrySnapshot, workspace: &str) -> bool {
    registry
        .graphical_panes
        .iter()
        .any(|pane| pane.workspace_id == workspace)
}

/// A workspace survives a restart without its displays only if something other
/// than its chat remains in it.
fn retains_workspace(record: &Record, workspace: &Workspace) -> bool {
    let registry = &record.registry;
    !has_display(registry, &workspace.id)
        || DurableWindows {
            workspace_id: &workspace.id,
            windows: &workspace.windows,
            registry,
            replacements: &record.gui_replacements,
        }
        .retained()
        .any(|(window, _)| {
            chat::of(registry, &workspace.id).is_none_or(|pane| pane.window_id != window.id)
                || registry
                    .panes
                    .iter()
                    .any(|pane| pane.window_id.as_deref() == Some(&window.id))
        })
}

pub(super) struct DurableChats<'a>(pub(super) &'a Record);

impl DurableChats<'_> {
    pub(super) fn is_empty(&self) -> bool {
        self.0.registry.chat_panes.is_empty()
    }
}

impl Serialize for DurableChats<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let registry = &self.0.registry;
        if registry.graphical_panes.is_empty() {
            return registry.chat_panes.serialize(serializer);
        }
        serializer.collect_seq(registry.chat_panes.iter().filter(|pane| {
            registry
                .workspaces
                .iter()
                .find(|workspace| workspace.id == pane.workspace_id)
                .is_some_and(|workspace| retains_workspace(self.0, workspace))
        }))
    }
}

#[derive(Serialize)]
struct DurableWorkspace<'a> {
    id: &'a str,
    name: &'a str,
    revision: u64,
    windows: DurableWindows<'a>,
}

struct DurableWindows<'a> {
    workspace_id: &'a str,
    windows: &'a [Window],
    registry: &'a RegistrySnapshot,
    replacements: &'a BTreeMap<String, GuiReplacement>,
}

impl<'a> DurableWindows<'a> {
    fn retained(&self) -> impl Iterator<Item = (&'a Window, bool)> + '_ {
        self.windows.iter().filter_map(|window| {
            let graphical =
                self.registry.graphical_panes.iter().any(|pane| {
                    pane.workspace_id == self.workspace_id && pane.window_id == window.id
                });
            (!graphical
                || self.registry.panes.iter().any(|pane| {
                    pane.workspace_id.as_deref() == Some(self.workspace_id)
                        && pane.window_id.as_deref() == Some(&window.id)
                })
                || chat::of(self.registry, self.workspace_id)
                    .is_some_and(|pane| pane.window_id == window.id))
            .then_some((window, graphical))
        })
    }
}

impl Serialize for DurableWindows<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(None)?;
        for (window, graphical) in self.retained() {
            if graphical {
                sequence.serialize_element(&DurableWindow {
                    id: &window.id,
                    name: &window.name,
                    revision: window.revision,
                    layout: window
                        .layout
                        .as_ref()
                        .and_then(|layout| terminal_layout(layout, self.replacements, &window.id)),
                })?;
            } else {
                sequence.serialize_element(window)?;
            }
        }
        sequence.end()
    }
}

#[derive(Serialize)]
struct DurableWindow<'a> {
    id: &'a str,
    name: &'a str,
    revision: u64,
    layout: Option<DurableLayout<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum DurableLayout<'a> {
    Borrowed(&'a LayoutNode),
    Shell {
        kind: &'static str,
        pane_id: &'a str,
    },
    Split(Box<DurableSplit<'a>>),
}

#[derive(Serialize)]
struct DurableSplit<'a> {
    kind: &'static str,
    axis: Axis,
    ratio: u16,
    first: DurableLayout<'a>,
    second: DurableLayout<'a>,
}

fn terminal_layout<'a>(
    node: &'a LayoutNode,
    replacements: &'a BTreeMap<String, GuiReplacement>,
    window_id: &str,
) -> Option<DurableLayout<'a>> {
    match node {
        LayoutNode::Graphical { pane_id } => replacements
            .get(pane_id)
            .filter(|entry| entry.window_id == window_id)
            .map(|entry| DurableLayout::Shell {
                kind: "leaf",
                pane_id: &entry.shell_id,
            }),
        LayoutNode::Leaf { .. } | LayoutNode::Chat { .. } => Some(DurableLayout::Borrowed(node)),
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => match (
            terminal_layout(first, replacements, window_id),
            terminal_layout(second, replacements, window_id),
        ) {
            (Some(DurableLayout::Borrowed(left)), Some(DurableLayout::Borrowed(right)))
                if std::ptr::eq(left, first.as_ref()) && std::ptr::eq(right, second.as_ref()) =>
            {
                Some(DurableLayout::Borrowed(node))
            }
            (Some(first), Some(second)) => Some(DurableLayout::Split(Box::new(DurableSplit {
                kind: "split",
                axis: *axis,
                ratio: *ratio,
                first,
                second,
            }))),
            (first, second) => first.or(second),
        },
    }
}

/// Remove layout nodes and metadata that the requester can't decode. A window
/// holding nothing but an unsupported chat pane is omitted.
pub(super) fn project_legacy_result(result: &mut Value, support: wire::ReplySupport) {
    if support.graphical_panes && support.chat_panes {
        return;
    }
    let Some(registry) = result.get_mut("registry").and_then(Value::as_object_mut) else {
        return;
    };
    let mut chat_windows = Vec::new();
    if !support.chat_panes
        && let Some(Value::Array(chats)) = registry.remove("chat_panes")
    {
        chat_windows = chats
            .into_iter()
            .map(|mut pane| pane["window_id"].take())
            .filter(|window| {
                !["panes", "graphical_panes"].iter().any(|key| {
                    registry
                        .get(*key)
                        .and_then(Value::as_array)
                        .is_some_and(|panes| panes.iter().any(|pane| pane["window_id"] == *window))
                })
            })
            .collect();
    }
    if !support.graphical_panes {
        registry.remove("graphical_panes");
    }
    if let Some(workspaces) = registry.get_mut("workspaces").and_then(Value::as_array_mut) {
        for workspace in workspaces {
            if let Some(windows) = workspace.get_mut("windows").and_then(Value::as_array_mut) {
                windows.retain(|window| !chat_windows.contains(&window["id"]));
                for window in windows {
                    if let Some(layout) = window.get_mut("layout") {
                        prune_wire_layout(layout, support);
                    }
                }
            }
        }
    }
}

pub(super) fn prune_wire_layout(layout: &mut Value, support: wire::ReplySupport) {
    match layout["kind"].as_str() {
        Some("graphical") if !support.graphical_panes => *layout = Value::Null,
        Some("chat") if !support.chat_panes => *layout = Value::Null,
        Some("split") => {
            prune_wire_layout(&mut layout["first"], support);
            prune_wire_layout(&mut layout["second"], support);
            if layout["first"].is_null() {
                *layout = std::mem::take(&mut layout["second"]);
            } else if layout["second"].is_null() {
                *layout = std::mem::take(&mut layout["first"]);
            }
        }
        _ => {}
    }
}
#[cfg(test)]
mod durable_layout_tests {
    use super::*;

    #[test]
    fn recovery_restores_the_replaced_shell_but_not_ordinary_graphical_leaves() {
        let layout = LayoutNode::Split {
            axis: Axis::Horizontal,
            ratio: 400,
            first: Box::new(LayoutNode::Graphical {
                pane_id: "replacement".into(),
            }),
            second: Box::new(LayoutNode::Graphical {
                pane_id: "external".into(),
            }),
        };
        let replacements = BTreeMap::from([(
            "replacement".into(),
            GuiReplacement {
                shell_id: "original-shell".into(),
                shell: Default::default(),
                window_id: "original-window".into(),
                recipient: Default::default(),
            },
        )]);
        let recover = |window| {
            serde_json::from_value::<Option<LayoutNode>>(
                serde_json::to_value(terminal_layout(&layout, &replacements, window)).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            recover("original-window"),
            Some(LayoutNode::Leaf {
                pane_id: "original-shell".into()
            })
        );
        assert_eq!(recover("another-window"), None);
    }
}
