use super::*;
use bkpr_protocol::display::DisplayTarget;
use std::os::unix::{fs::FileTypeExt, net::SocketAddr};

const MAX_GRAPHICAL_PANES: usize = 128;
#[cfg(target_os = "linux")]
const MAX_MANAGED_STARTUPS: usize = 4;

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
            ensure!(!owned.display.exited(), "private Xvnc has already exited");
            return owned.display.open_viewport_host();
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
        let uid = unsafe { libc::geteuid() };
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
        self.register_graphical(placement, title, Arc::new(source), client, None)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn launch_managed_graphical(
        &self,
        spec: GraphicalLaunchSpec,
        client: Option<&sessions::ClientLease>,
        control: Option<&control::ControlOrigin<'_>>,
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
            check_placement(&state.record.registry, &placement)?;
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
            self.register_graphical(placement, title, source, client, control)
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
    ) -> Result<Value> {
        let transaction = self.inner.transaction.lock().unwrap();
        self.authorize_control(control)?;
        let mut next = {
            let state = self.inner.state.lock().unwrap();
            self.check_graphical_admission(&state, &placement, client, source.is_managed())?;
            state.record.clone()
        };
        let GraphicalPlacement {
            workspace_id,
            window_id,
            expected_revision,
            split,
            ..
        } = placement;
        let pane_id = Uuid::new_v4().to_string();
        let generation = next_revision(next.registry.revision)?;
        let owner = next
            .registry
            .workspaces
            .iter_mut()
            .find(|w| w.id == workspace_id)
            .context("unknown workspace")?;
        let window = window(owner, &window_id, expected_revision)?;
        let leaf = LayoutNode::Graphical {
            pane_id: pane_id.clone(),
        };
        match (window.layout.as_mut(), split) {
            (None, None) => window.layout = Some(leaf),
            (Some(layout), Some(split)) => {
                ensure!(
                    (1..1000).contains(&split.ratio),
                    "split ratio must be 1..999 thousandths"
                );
                let target = find_leaf(layout, &split.pane_id)
                    .context("split target is not a leaf of the owning window")?;
                let first = match target {
                    LayoutNode::Leaf { pane_id } => LayoutNode::Leaf {
                        pane_id: std::mem::take(pane_id),
                    },
                    LayoutNode::Graphical { pane_id } => LayoutNode::Graphical {
                        pane_id: std::mem::take(pane_id),
                    },
                    LayoutNode::Split { .. } => unreachable!("find_leaf returns only leaves"),
                };
                *target = LayoutNode::Split {
                    axis: split.axis,
                    ratio: split.ratio,
                    first: Box::new(first),
                    second: Box::new(leaf),
                };
            }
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
            },
            |state| json!({"registry": registry_snapshot(state), "pane_id": pane_id, "display_target": target}),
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
                    let _ = registry.close_graphical_inner(&pane_id, true, Some(&exact));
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
        supports_graphical: bool,
    ) -> Result<Option<Value>> {
        self.close_graphical_inner(id, supports_graphical, None)
    }

    fn close_graphical_inner(
        &self,
        id: &str,
        supports_graphical: bool,
        exact: Option<&Arc<GraphicalSource>>,
    ) -> Result<Option<Value>> {
        let transaction = self.inner.transaction.lock().unwrap();
        let (mut next, info, source) = {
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
            require_graphical_support(supports_graphical)?;
            ensure!(
                !state.closing && !self.session_end_requested(),
                SessionClosing("session is closing")
            );
            workspace_available(&state, &info.workspace_id)?;
            window_available(&state, &info.window_id)?;
            (state.record.clone(), info.clone(), source.clone())
        };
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
                        workspace
                            .windows
                            .iter()
                            .any(|window| !state.closing_windows.contains(&window.id))
                    });
                ensure!(
                    available_window_remains,
                    "session busy: workspace creation in progress"
                );
            }
        }
        next.registry.revision = next_revision(next.registry.revision)?;
        validate_record(&next)?;
        let receipt = commit_projected(
            &self.inner,
            next,
            |state| {
                state.graphical_sources.remove(id);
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
                .close_graphical_inner(&pane, true, Some(&source))?
                .is_some();
        }
        Ok(retired)
    }
}

#[cfg(target_os = "linux")]
fn check_placement(registry: &RegistrySnapshot, placement: &GraphicalPlacement) -> Result<()> {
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
                contains_leaf(layout, &split.pane_id),
                "split target is not a leaf of the owning window"
            );
            Ok(())
        }
        _ => bail!("select a split target exactly when the owning window has a layout"),
    }
}

#[cfg(target_os = "linux")]
fn contains_leaf(layout: &LayoutNode, id: &str) -> bool {
    match layout {
        LayoutNode::Split { first, second, .. } => {
            contains_leaf(first, id) || contains_leaf(second, id)
        }
        LayoutNode::Leaf { pane_id } | LayoutNode::Graphical { pane_id } => pane_id == id,
    }
}

fn find_leaf<'a>(layout: &'a mut LayoutNode, id: &str) -> Option<&'a mut LayoutNode> {
    match layout {
        LayoutNode::Split { first, second, .. } => {
            find_leaf(first, id).or_else(|| find_leaf(second, id))
        }
        LayoutNode::Leaf { pane_id } | LayoutNode::Graphical { pane_id } if pane_id == id => {
            Some(layout)
        }
        _ => None,
    }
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

pub(super) struct DurableWorkspaces<'a>(pub(super) &'a RegistrySnapshot);

impl Serialize for DurableWorkspaces<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let registry = self.0;
        if registry.graphical_panes.is_empty() {
            return registry.workspaces.serialize(serializer);
        }
        let mut sequence = serializer.serialize_seq(None)?;
        for workspace in &registry.workspaces {
            if !registry
                .graphical_panes
                .iter()
                .any(|pane| pane.workspace_id == workspace.id)
            {
                sequence.serialize_element(workspace)?;
                continue;
            }
            let windows = DurableWindows {
                workspace_id: &workspace.id,
                windows: &workspace.windows,
                registry,
            };
            if windows.retained().next().is_some() {
                sequence.serialize_element(&DurableWorkspace {
                    id: &workspace.id,
                    name: &workspace.name,
                    revision: workspace.revision,
                    windows,
                })?;
            }
        }
        sequence.end()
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
                }))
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
                    layout: window.layout.as_ref().and_then(terminal_layout),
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

fn terminal_layout(node: &LayoutNode) -> Option<DurableLayout<'_>> {
    match node {
        LayoutNode::Graphical { .. } => None,
        LayoutNode::Leaf { .. } => Some(DurableLayout::Borrowed(node)),
        LayoutNode::Split {
            axis,
            ratio,
            first,
            second,
        } => match (terminal_layout(first), terminal_layout(second)) {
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

pub(super) fn project_legacy_result(result: &mut Value) {
    let Some(registry) = result.get_mut("registry").and_then(Value::as_object_mut) else {
        return;
    };
    if registry.remove("graphical_panes").is_none() {
        return;
    }
    if let Some(workspaces) = registry.get_mut("workspaces").and_then(Value::as_array_mut) {
        for workspace in workspaces {
            if let Some(windows) = workspace.get_mut("windows").and_then(Value::as_array_mut) {
                for window in windows {
                    if let Some(layout) = window.get_mut("layout") {
                        prune_wire_layout(layout);
                    }
                }
            }
        }
    }
}

pub(super) fn prune_wire_layout(layout: &mut Value) {
    match layout["kind"].as_str() {
        Some("graphical") => *layout = Value::Null,
        Some("split") => {
            prune_wire_layout(&mut layout["first"]);
            prune_wire_layout(&mut layout["second"]);
            if layout["first"].is_null() {
                *layout = std::mem::take(&mut layout["second"]);
            } else if layout["second"].is_null() {
                *layout = std::mem::take(&mut layout["first"]);
            }
        }
        _ => {}
    }
}
